import { describe, expect, it } from "bun:test";
import { createHash } from "node:crypto";

import { RustRunsReaderClient, type RustCoverageGapItem } from "../src/rust-runs-client";

const token = "synthetic-internal-token-".padEnd(32, "x");

const terminalFixture = () => ({
  projectId: "project-a", jobId: "job-a", workerId: "worker-a", claimId: "claim-a", fence: "2", status: "completed" as const,
  state: {
    id: "job-a", projectId: "project-a", status: "completed", startedAt: "2026-12-19T10:00:00.000Z",
    finishedAt: "2026-12-19T10:01:00.000Z", catalogChunks: 0,
    progress: { phase: "completed", total: 0, current: 0, currentFile: "src/файл-🚀.ts" },
  },
  catalog: { summary: '{"fixture":"summary"}\n', full: '{"fixture":"full"}' },
});

it("reconciles one ambiguous terminal POST against its captured state and exact catalog digest", async () => {
  const input = terminalFixture();
  const original = terminalFixture();
  const canonical = '{"catalogChunks":0,"finishedAt":"2026-12-19T10:01:00.000Z","id":"job-a","progress":{"current":0,"currentFile":"src/файл-🚀.ts","phase":"completed","total":0},"projectId":"project-a","startedAt":"2026-12-19T10:00:00.000Z","status":"completed"}';
  const fields = ["project-a", "job-a", "worker-a", "claim-a", Buffer.from("0000000000000002", "hex"), "completed",
    canonical, original.catalog.summary, original.catalog.full];
  const framedFields = fields.flatMap((field) => {
    const bytes = Buffer.from(field);
    return [Buffer.from(bytes.length.toString(16).padStart(16, "0"), "hex"), bytes];
  });
  const requestDigest = createHash("sha256").update(Buffer.concat([Buffer.from("veriqorn/index-job-terminal/v2\0"), ...framedFields])).digest("hex");
  const receipt = { projectId: "project-a", jobId: "job-a", fence: "2", status: "completed" as const, createdOrder: "7",
    published: true, requestDigest, state: original.state };
  const calls: string[] = [];
  let mode = "lost";
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls.push(String(init?.method));
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-jobs/job-a/terminal");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    expect(init?.redirect).toBe("error");
    if (init?.method === "POST" && mode === "lost") {
      expect(JSON.parse(String(init.body))).toEqual({ workerId: "worker-a", claimId: "claim-a", fence: "2", status: "completed",
        catalog: original.catalog, state: original.state });
      input.state.finishedAt = "2026-12-20T10:01:00.000Z";
      input.catalog.full += " ";
      throw new Error("synthetic response lost");
    }
    if (init?.method === "POST") return new Response(null, { status: 409 });
    return Response.json(receipt);
  });
  expect(await client.finalizeIndexJob(input)).toEqual(receipt);
  expect(calls.splice(0)).toEqual(["POST", "GET"]);
  mode = "conflict";
  expect(await client.finalizeIndexJob({ ...original, catalog: { ...original.catalog, full: `${original.catalog.full}\n` } })).toBeUndefined();
  expect(calls).toEqual(["POST", "GET"]);
});

it("rejects ambiguous objects, invalid terminal state, and byte limits before HTTP", async () => {
  const input = terminalFixture();
  let networkCalls = 0;
  let serializationCalls = 0;
  const cycle = { ...input.state, progress: {} };
  cycle.progress = cycle;
  const custom = Object.create({ toJSON: () => { serializationCalls++; return input.state; } });
  Object.assign(custom, input.state);
  const accessor = { ...input.state, get finishedAt() { serializationCalls++; return input.state.finishedAt; } };
  const client = new RustRunsReaderClient("http://localhost:9090", token, async () => {
    networkCalls++;
    return new Response(null, { status: 404 });
  });
  for (const state of [cycle, custom, accessor, { ...input.state, projectId: "project-b" },
    { ...input.state, extra: true }, { ...input.state, finishedAt: "2026-02-30T10:01:00.000Z" },
    { ...input.state, progress: { ...input.state.progress, current: 0.5, total: 0.5 } },
    { ...input.state, progress: { ...input.state.progress, currentFile: "\u0001".repeat(16 * 1024) } },
  ]) expect(await client.finalizeIndexJob({ ...input, state })).toBeUndefined();
  expect(await client.finalizeIndexJob({ ...input, fence: "9223372036854775808" })).toBeUndefined();
  expect(await client.finalizeIndexJob({ ...input, catalog: { ...input.catalog, full: "é".repeat(4 * 1024 * 1024 + 1) } })).toBeUndefined();
  expect(await client.getIndexJobTerminal("é".repeat(33), input.jobId)).toBeUndefined();
  expect(await client.getIndexJobTerminal(input.projectId, "..")).toBeUndefined();
  expect(networkCalls).toBe(0);
  expect(serializationCalls).toBe(0);
});

it("scopes failure prompt requests and rejects invalid receipts", async () => {
  const input = { testName: "case", failureMessage: "", stackTrace: "", evidence: [{ source: "trace", title: "a", uri: "", relevanceScore: 0.89 }] };
  let mode = "ok";
  let calls = 0;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toContain("/projects/p/runs/7/results/r/ai/failure-prompt");
    expect(JSON.parse(String(init?.body))).toMatchObject({ projectId: "p", testRunId: 7, resultId: "r" });
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    return Response.json({ projectId: mode === "foreign" ? "other" : "p", testRunId: mode === "run" ? 8 : 7, resultId: mode === "result" ? "other" : "r", prompt: mode === "unsupported" ? null : "synthetic" });
  });
  expect(await client.buildFailureAnalysisPrompt("p", 7, "r", input)).toBe("synthetic");
  for (mode of ["foreign", "run", "result", "unsupported"]) expect(await client.buildFailureAnalysisPrompt("p", 7, "r", input)).toBeUndefined();
  expect(await client.buildFailureAnalysisPrompt("p", 0, "r", input)).toBeUndefined();
  expect(await client.buildFailureAnalysisPrompt("p", 7, "", input)).toBeUndefined();
  expect(calls).toBe(5);
});

it("projects prompt input and refuses split surrogates or oversized bodies before dispatch", async () => {
  let calls = 0;
  let body: any;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (_url, init) => {
    calls++;
    body = JSON.parse(String(init?.body));
    return Response.json({ projectId: "p", testRunId: 7, resultId: "r", prompt: "synthetic" });
  });
  const item = { source: "trace", title: "frame", uri: "", relevanceScore: 0.89, snippet: "s".repeat(600), unused: "discarded" };
  const input = { testName: "case", failureMessage: "f".repeat(2100), stackTrace: "t".repeat(4100), evidence: Array(11).fill(item), unused: "discarded" };
  expect(await client.buildFailureAnalysisPrompt("p", 7, "r", input)).toBe("synthetic");
  expect(body.failureMessage).toHaveLength(2000);
  expect(body.stackTrace).toHaveLength(4000);
  expect(body.evidence).toHaveLength(10);
  expect(body.evidence[0].snippet).toHaveLength(500);
  expect(body.unused).toBeUndefined();
  expect(body.evidence[0].unused).toBeUndefined();
  expect(await client.buildFailureAnalysisPrompt("p", 7, "r", { ...input, failureMessage: "x".repeat(1999) + "🚀" })).toBeUndefined();
  expect(await client.buildFailureAnalysisPrompt("p", 7, "r", { ...input, stackTrace: "x".repeat(3999) + "🚀" })).toBeUndefined();
  expect(await client.buildFailureAnalysisPrompt("p", 7, "r", { ...input, evidence: [{ ...item, snippet: "x".repeat(499) + "🚀" }] })).toBeUndefined();
  expect(await client.buildFailureAnalysisPrompt("p", 7, "r", { ...input, evidence: [{ ...item, relevanceScore: Infinity }] })).toBeUndefined();
  expect(await client.buildFailureAnalysisPrompt("p", 7, "r", { ...input, testName: "x".repeat(1024 * 1024) })).toBeUndefined();
  expect(calls).toBe(1);
});

it("bounds Rust index chunk requests and rejects malformed or unsupported chunk receipts", async () => {
  const content = "x".repeat(1601);
  const expected = [content.slice(0, 1600), content.slice(1440)];
  let responseBody: unknown = expected;
  let responseStatus = 200;
  let requestBody: unknown;
  let calls = 0;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/ai/index-chunks");
    expect(init?.method).toBe("POST");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    requestBody = JSON.parse(String(init?.body));
    return new Response(JSON.stringify(responseBody), { status: responseStatus, headers: { "Content-Type": "application/json" } });
  });
  expect(await client.splitIndexContent(content)).toEqual(expected);
  expect(requestBody).toEqual({ content });

  responseBody = [expected[0]];
  expect(await client.splitIndexContent(content)).toBeUndefined();
  responseBody = [expected[0], "y".repeat(161)];
  expect(await client.splitIndexContent(content)).toBeUndefined();
  responseBody = ["z".repeat(1600), "z".repeat(161)];
  expect(await client.splitIndexContent(content)).toBeUndefined();

  const splitPair = `${"x".repeat(1599)}🚀${"y".repeat(20)}`;
  responseBody = [splitPair.slice(0, 1600), splitPair.slice(1440)];
  expect(await client.splitIndexContent(splitPair)).toBeUndefined();
  responseStatus = 422;
  expect(await client.splitIndexContent(content)).toBeUndefined();
  const callsBeforeOversize = calls;
  expect(await client.splitIndexContent("x".repeat(256 * 1024))).toBeUndefined();
  expect(calls).toBe(callsBeforeOversize);
});

it("writes only bounded valid AI catalog JSON to the exact project and key endpoint", async () => {
  const value = JSON.stringify({ generatedAt: "2026-12-19T00:00:00.000Z", repositoryIds: ["fixture"], chunkCount: 1 });
  let calls = 0;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-catalog/summary");
    expect(init?.method).toBe("PUT");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    expect(JSON.parse(String(init?.body))).toEqual({ value });
    return new Response(null, { status: 204 });
  });
  expect(await client.trySetAiIndexCatalog("project-a", "summary", value)).toBe(true);
  expect(await client.trySetAiIndexCatalog("bad:project", "summary", value)).toBe(false);
  expect(await client.trySetAiIndexCatalog("project-a", "full", "not-json")).toBe(false);
  expect(await client.trySetAiIndexCatalog("project-a", "summary", "{}")).toBe(false);
  expect(await client.trySetAiIndexCatalog("project-a", "full", JSON.stringify({ generatedAt: "now", repositoryIds: ["allowed"], chunks: [
    { filePath: "a", content: "b", chunkIndex: 0, repositoryId: "foreign", tokens: [] },
  ] }))).toBe(false);
  const oversized = JSON.stringify({ generatedAt: "2026-12-19T00:00:00.000Z", repositoryIds: [], chunkCount: 0, padding: "x".repeat(8 * 1024 * 1024) });
  expect(await client.trySetAiIndexCatalog("project-a", "summary", oversized)).toBe(false);
  expect(calls).toBe(1);
  const rejected = new RustRunsReaderClient("http://localhost:9090", token, async () => Response.json({ error: "ambiguous" }, { status: 500 }));
  await expect(rejected.trySetAiIndexCatalog("project-a", "summary", value)).rejects.toThrow("HTTP 500");
});

it("reads bounded AI catalog values from the exact scoped endpoint and validates the receipt", async () => {
  let response: unknown = { projectId: "project-a", value: '{"catalog":true}' };
  let status = 200;
  let calls = 0;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-catalog/full");
    expect(init?.method).toBe("GET");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    return Response.json(response, { status });
  });
  expect(await client.getAiIndexCatalog("project-a", "full")).toBe('{"catalog":true}');
  response = { projectId: "project-a", value: null };
  expect(await client.getAiIndexCatalog("project-a", "full")).toBeNull();
  response = { projectId: "project-b", value: "foreign" };
  expect(await client.getAiIndexCatalog("project-a", "full")).toBeUndefined();
  response = { projectId: "project-a", value: 1 };
  expect(await client.getAiIndexCatalog("project-a", "full")).toBeUndefined();
  response = { projectId: "project-a", value: "x".repeat(8 * 1024 * 1024 + 1) };
  expect(await client.getAiIndexCatalog("project-a", "full")).toBeUndefined();
  status = 413;
  expect(await client.getAiIndexCatalog("project-a", "full")).toBeUndefined();
  expect(await client.getAiIndexCatalog("bad:project", "full")).toBeUndefined();
  expect(calls).toBe(6);
});

it("reads a bounded raw AI catalog pair only for the exact project receipt", async () => {
  const summary = '{ "generatedAt":"t", "repositoryIds":[], "chunkCount":0 }';
  const full = '{"generatedAt":"t","repositoryIds":[],"chunks":[]}';
  let receipt: unknown = { projectId: "project-a", summary, full, createdOrder: "42" };
  let status = 200;
  let calls = 0;
  let responseFactory = () => Response.json(receipt, { status });
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-catalog-pair");
    expect(init?.method).toBe("GET");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    return responseFactory();
  });
  expect(await client.getAiIndexCatalogPair("project-a")).toEqual({ projectId: "project-a", summary, full, createdOrder: "42" });
  receipt = { projectId: "project-b", summary, full, createdOrder: null };
  expect(await client.getAiIndexCatalogPair("project-a")).toBeUndefined();
  for (const createdOrder of ["0", "01", "-1", "9223372036854775808", "not-a-number"]) {
    receipt = { projectId: "project-a", summary, full, createdOrder };
    expect(await client.getAiIndexCatalogPair("project-a")).toBeUndefined();
  }
  receipt = { projectId: "project-a", summary, full, createdOrder: null };
  for (const [badSummary, badFull] of [
    ["not-json", full],
    [summary, "not-json"],
    [summary.replace('"generatedAt":"t"', '"generatedAt":"other"'), full],
    [summary.replace('"chunkCount":0', '"chunkCount":1'), full],
    [summary.replace('"repositoryIds":[]', '"repositoryIds":["repo"]'), full],
    [summary, '{"generatedAt":"t","repositoryIds":["repo"],"chunks":[{"repositoryId":"foreign","filePath":"a","content":"b","chunkIndex":0,"tokens":[]}]}'],
  ]) {
    receipt = { projectId: "project-a", summary: badSummary, full: badFull, createdOrder: null };
    expect(await client.getAiIndexCatalogPair("project-a")).toBeUndefined();
  }
  const maxCatalogBytes = 8 * 1024 * 1024;
  const atByteLimit = (catalog: Record<string, unknown>) => {
    const empty = JSON.stringify({ ...catalog, padding: "" });
    const padded = JSON.stringify({ ...catalog, padding: "x".repeat(maxCatalogBytes - Buffer.byteLength(empty)) });
    expect(Buffer.byteLength(padded)).toBe(maxCatalogBytes);
    return padded;
  };
  const boundarySummary = atByteLimit({ generatedAt: "t", repositoryIds: [], chunkCount: 0 });
  const boundaryFull = atByteLimit({ generatedAt: "t", repositoryIds: [], chunks: [] });
  receipt = { projectId: "project-a", summary: boundarySummary, full: boundaryFull, createdOrder: "9223372036854775807" };
  expect(await client.getAiIndexCatalogPair("project-a")).toEqual({ projectId: "project-a", summary: boundarySummary, full: boundaryFull, createdOrder: "9223372036854775807" });
  receipt = { projectId: "project-a", summary: "x".repeat(maxCatalogBytes + 1), full, createdOrder: null };
  expect(await client.getAiIndexCatalogPair("project-a")).toBeUndefined();
  receipt = { projectId: "project-a", summary, full, createdOrder: null };
  responseFactory = () => new Response(JSON.stringify(receipt), { status, headers: { "content-length": "1" } });
  expect(await client.getAiIndexCatalogPair("project-a")).toBeUndefined();
  responseFactory = () => new Response(JSON.stringify(receipt), { status, headers: { "content-length": String(4 * maxCatalogBytes + 1025) } });
  expect(await client.getAiIndexCatalogPair("project-a")).toBeUndefined();
  responseFactory = () => new Response(new ReadableStream<Uint8Array>({
    start(controller) {
      const chunk = new Uint8Array(8 * 1024 * 1024);
      for (let index = 0; index < 4; index++) controller.enqueue(chunk);
      controller.enqueue(new Uint8Array(1025));
      controller.close();
    },
  }), { status });
  expect(await client.getAiIndexCatalogPair("project-a")).toBeUndefined();
  status = 409;
  responseFactory = () => Response.json(receipt, { status });
  expect(await client.getAiIndexCatalogPair("project-a")).toBeUndefined();
  expect(await client.getAiIndexCatalogPair("bad:project")).toBeUndefined();
  expect(await client.getAiIndexCatalogPair("🚀".repeat(17))).toBeUndefined();
  expect(calls).toBeGreaterThan(10);
});

it("computes scoped document frequencies and verifies Rust order and counts against the Bun oracle", async () => {
  const chunks = [["alpha", "alpha", "🚀", ""], [], ["alpha", "beta", "🚀"]];
  const expected = [
    { token: "alpha", count: 2 },
    { token: "🚀", count: 2 },
    { token: "", count: 1 },
    { token: "beta", count: 1 },
  ];
  let receipt: unknown = { projectId: "project-a", entries: expected };
  let status = 200;
  let calls = 0;
  let requestBody: unknown;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-doc-frequency");
    expect(init?.method).toBe("POST");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    requestBody = JSON.parse(String(init?.body));
    return Response.json(receipt, { status });
  });
  expect(await client.computeAiIndexDocFrequency("project-a", chunks)).toEqual(expected);
  expect(requestBody).toEqual({ projectId: "project-a", chunks });
  receipt = { projectId: "project-a", entries: [...expected].reverse() };
  expect(await client.computeAiIndexDocFrequency("project-a", chunks)).toBeUndefined();
  receipt = { projectId: "project-b", entries: expected };
  expect(await client.computeAiIndexDocFrequency("project-a", chunks)).toBeUndefined();
  receipt = { projectId: "project-a", entries: expected.map((entry, index) => ({ ...entry, count: index === 0 ? 1 : entry.count })) };
  expect(await client.computeAiIndexDocFrequency("project-a", chunks)).toBeUndefined();
  status = 413;
  expect(await client.computeAiIndexDocFrequency("project-a", chunks)).toBeUndefined();
  expect(await client.computeAiIndexDocFrequency("bad:project", chunks)).toBeUndefined();
  const callsBeforeInvalid = calls;
  expect(await client.computeAiIndexDocFrequency("project-a", [["valid", 1] as unknown as string[]])).toBeUndefined();
  expect(await client.computeAiIndexDocFrequency("project-a", Array(16_385).fill([]))).toBeUndefined();
  expect(await client.computeAiIndexDocFrequency("project-a", [["x".repeat(4 * 1024 * 1024)]])).toBeUndefined();
  expect(calls).toBe(callsBeforeInvalid);
});

it("scores scoped path hints with exact Bun normalization, duplicate handling, and receipt checks", async () => {
  const filePaths = ["src\\auth.ts", "docs/auth.ts", "src/profile.ts", "src/Файл.ts"];
  const hints = ["src/auth.ts", "auth.ts", "auth.ts", "./src/auth.ts", "", "Файл.ts"];
  const expected = [60, 60, 0, 15];
  let entries: unknown = filePaths.map((filePath, index) => ({ filePath, bonus: expected[index] }));
  let projectId = "project-a";
  let status = 200;
  let calls = 0;
  let body: unknown;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-path-hints");
    expect(init?.method).toBe("POST");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    body = JSON.parse(String(init?.body));
    return Response.json({ projectId, entries }, { status });
  });
  expect(await client.scoreAiIndexPathHints("project-a", filePaths, hints)).toEqual(expected);
  expect(body).toEqual({ projectId: "project-a", filePaths, hints });
  entries = filePaths.map((filePath, index) => ({ filePath, bonus: index === 0 ? 75 : expected[index] }));
  expect(await client.scoreAiIndexPathHints("project-a", filePaths, hints)).toBeUndefined();
  entries = filePaths.map((filePath, index) => ({ filePath: index === 0 ? "foreign/path.ts" : filePath, bonus: expected[index] }));
  expect(await client.scoreAiIndexPathHints("project-a", filePaths, hints)).toBeUndefined();
  projectId = "project-b";
  expect(await client.scoreAiIndexPathHints("project-a", filePaths, hints)).toBeUndefined();
  projectId = "project-a";
  status = 413;
  expect(await client.scoreAiIndexPathHints("project-a", filePaths, hints)).toBeUndefined();
  expect(await client.scoreAiIndexPathHints("bad:project", filePaths, hints)).toBeUndefined();
  const callsBeforeInvalid = calls;
  expect(await client.scoreAiIndexPathHints("project-a", ["x".repeat(1024 * 1024)], hints)).toBeUndefined();
  expect(await client.scoreAiIndexPathHints("project-a", Array(4097).fill("x"), hints)).toBeUndefined();
  expect(await client.scoreAiIndexPathHints("project-a", filePaths, Array(257).fill("x"))).toBeUndefined();
  expect(calls).toBe(callsBeforeInvalid);
});

it("scores legacy retrieval path hints with case-sensitive substring and receipt checks", async () => {
  const filePaths = ["src/auth.ts", "src/Файл.ts", "src/other.ts"];
  const hints = ["auth", "auth", "", "AUTH", "Файл"];
  const expected = [6, 4, 2];
  let entries: unknown = filePaths.map((filePath, index) => ({ filePath, boost: expected[index] }));
  let projectId = "project-a";
  let status = 200;
  let calls = 0;
  let body: unknown;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/retrieval-path-hints");
    expect(init?.method).toBe("POST");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    body = JSON.parse(String(init?.body));
    return Response.json({ projectId, entries }, { status });
  });
  expect(await client.scoreAiRetrievalPathHints("project-a", filePaths, hints)).toEqual(expected);
  expect(body).toEqual({ projectId: "project-a", filePaths, hints });
  entries = filePaths.map((filePath, index) => ({ filePath, boost: index === 0 ? 8 : expected[index] }));
  expect(await client.scoreAiRetrievalPathHints("project-a", filePaths, hints)).toBeUndefined();
  entries = filePaths.map((filePath, index) => ({ filePath: index === 0 ? "foreign/path.ts" : filePath, boost: expected[index] }));
  expect(await client.scoreAiRetrievalPathHints("project-a", filePaths, hints)).toBeUndefined();
  projectId = "project-b";
  expect(await client.scoreAiRetrievalPathHints("project-a", filePaths, hints)).toBeUndefined();
  projectId = "project-a";
  status = 413;
  expect(await client.scoreAiRetrievalPathHints("project-a", filePaths, hints)).toBeUndefined();
  expect(await client.scoreAiRetrievalPathHints("bad:project", filePaths, hints)).toBeUndefined();
  const callsBeforeInvalid = calls;
  expect(await client.scoreAiRetrievalPathHints("project-a", ["x".repeat(1024 * 1024)], hints)).toBeUndefined();
  expect(await client.scoreAiRetrievalPathHints("project-a", Array(4097).fill("x"), hints)).toBeUndefined();
  expect(await client.scoreAiRetrievalPathHints("project-a", filePaths, Array(257).fill("x"))).toBeUndefined();
  expect(calls).toBe(callsBeforeInvalid);
});

it("scores legacy retrieval symbol hints with case-sensitive content matching and receipt checks", async () => {
  const chunks = [
    { filePath: "src/a.ts", content: "export function renewProject() {}" },
    { filePath: "src/Файл.ts", content: "Файл" },
    { filePath: "src/other.ts", content: "no match" },
  ];
  const hints = ["renew", "renew", "", "RENEW", "Файл"];
  const expected = [9, 6, 3];
  let entries: unknown = chunks.map((chunk, index) => ({ filePath: chunk.filePath, bonus: expected[index] }));
  let projectId = "project-a";
  let status = 200;
  let calls = 0;
  let body: unknown;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/retrieval-symbol-hints");
    expect(init?.method).toBe("POST");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    body = JSON.parse(String(init?.body));
    return Response.json({ projectId, entries }, { status });
  });
  expect(await client.scoreAiRetrievalSymbolHints("project-a", chunks, hints)).toEqual(expected);
  expect(body).toEqual({ projectId: "project-a", chunks, hints });
  entries = chunks.map((chunk, index) => ({ filePath: chunk.filePath, bonus: index === 0 ? 12 : expected[index] }));
  expect(await client.scoreAiRetrievalSymbolHints("project-a", chunks, hints)).toBeUndefined();
  entries = chunks.map((chunk, index) => ({ filePath: index === 0 ? "foreign.ts" : chunk.filePath, bonus: expected[index] }));
  expect(await client.scoreAiRetrievalSymbolHints("project-a", chunks, hints)).toBeUndefined();
  projectId = "project-b";
  expect(await client.scoreAiRetrievalSymbolHints("project-a", chunks, hints)).toBeUndefined();
  projectId = "project-a";
  status = 413;
  expect(await client.scoreAiRetrievalSymbolHints("project-a", chunks, hints)).toBeUndefined();
  expect(await client.scoreAiRetrievalSymbolHints("bad:project", chunks, hints)).toBeUndefined();
  const callsBeforeInvalid = calls;
  expect(await client.scoreAiRetrievalSymbolHints("project-a", [{ filePath: "src/a.ts", content: "x".repeat(16 * 1024 + 1) }], hints)).toBeUndefined();
  expect(await client.scoreAiRetrievalSymbolHints("project-a", [{ filePath: "src/a.ts", content: "x".repeat(8 * 1024 * 1024) }], hints)).toBeUndefined();
  expect(await client.scoreAiRetrievalSymbolHints("project-a", Array(4097).fill({ filePath: "x", content: "" }), hints)).toBeUndefined();
  expect(await client.scoreAiRetrievalSymbolHints("project-a", chunks, Array(257).fill("x"))).toBeUndefined();
  expect(calls).toBe(callsBeforeInvalid);
});

it("verifies bounded index-job transition receipts without changing project scope", async () => {
  const before = {
    id: "job-a", projectId: "project-a", status: "queued", startedAt: "2026-12-19T10:00:00.000Z",
    catalogChunks: 0, progress: { current: 0, phase: "queued", total: 0 },
  };
  const event = { fields: { status: "running" }, progressPatch: { current: 0, phase: "preparing", total: 0 } };
  const expectedAfter = {
    id: "job-a", projectId: "project-a", status: "running", startedAt: before.startedAt,
    catalogChunks: 0, progress: { current: 0, phase: "preparing", total: 0 },
  };
  let receipt: unknown = {
    projectId: "project-a", jobId: "job-a", sequence: 1,
    after: {
      progress: { total: 0, phase: "preparing", current: 0 }, catalogChunks: 0,
      startedAt: before.startedAt, status: "running", projectId: "project-a", id: "job-a",
    },
  };
  let body: unknown;
  let calls = 0;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-job-transition");
    expect(init?.method).toBe("POST");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    body = JSON.parse(String(init?.body));
    return Response.json(receipt);
  });
  const input = { projectId: "project-a", jobId: "job-a", sequence: 1, before, event, expectedAfter };
  expect(await client.verifyAiIndexJobTransition(input)).toBe(true);
  expect(body).toEqual({ projectId: "project-a", jobId: "job-a", sequence: 1, before, event });
  receipt = { ...(receipt as object), sequence: 2 };
  expect(await client.verifyAiIndexJobTransition(input)).toBe(false);
  receipt = { ...(receipt as object), sequence: 1, projectId: "project-b" };
  expect(await client.verifyAiIndexJobTransition(input)).toBe(false);
  receipt = { projectId: "project-a", jobId: "job-a", sequence: 1, after: { ...expectedAfter, status: "failed" } };
  expect(await client.verifyAiIndexJobTransition(input)).toBe(false);
  const callsBeforeInvalid = calls;
  expect(await client.verifyAiIndexJobTransition({ ...input, projectId: "project-b" })).toBe(false);
  expect(await client.verifyAiIndexJobTransition({ ...input, jobId: "job-b" })).toBe(false);
  expect(await client.verifyAiIndexJobTransition({ ...input, sequence: 0 })).toBe(false);
  expect(await client.verifyAiIndexJobTransition({ ...input, before: { ...before, projectId: "project-b" } })).toBe(false);
  expect(calls).toBe(callsBeforeInvalid);
});

it("persists bounded index-job state snapshots using the internal bearer", async () => {
  const before = {
    id: "job-store", projectId: "project-a", status: "queued", startedAt: "2026-12-19T10:00:00.000Z",
    catalogChunks: 0, progress: { current: 0, phase: "queued", total: 0 },
  };
  const event = { fields: { status: "running" }, progressPatch: { current: 0, phase: "preparing", total: 0 } };
  const expectedAfter = {
    id: "job-store", projectId: "project-a", status: "running", startedAt: before.startedAt,
    catalogChunks: 0, progress: { current: 0, phase: "preparing", total: 0 },
  };
  let body: unknown;
  let calls = 0;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    calls++;
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-job-state");
    expect(init?.method).toBe("POST");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    const parsedBody = JSON.parse(String(init?.body)) as { sequence: number };
    body = parsedBody;
    return Response.json({ projectId: "project-a", jobId: "job-store", sequence: parsedBody.sequence, after: parsedBody.sequence === 0 ? before : expectedAfter });
  });
  const input = { projectId: "project-a", jobId: "job-store", sequence: 1, before, event, expectedAfter };
  expect(await client.persistAiIndexJobTransition(input)).toBe(true);
  expect(body).toEqual({ projectId: "project-a", jobId: "job-store", sequence: 1, before, event, expectedAfter });
  const initial = { projectId: "project-a", jobId: "job-store", sequence: 0, before, event: {}, expectedAfter: before };
  expect(await client.persistAiIndexJobTransition(initial)).toBe(true);
  expect(body).toEqual(initial);
  const beforeInvalid = calls;
  expect(await client.persistAiIndexJobTransition({ ...input, projectId: "project-b" })).toBe(false);
  expect(await client.persistAiIndexJobTransition({ ...input, sequence: 0 })).toBe(false);
  expect(calls).toBe(beforeInvalid);
});

it("reconciles ambiguous durable AI index-job enqueue without repeating the insert", async () => {
  const state = {
    id: "job-enqueue", projectId: "project-a", status: "queued", startedAt: "2026-12-19T10:00:00.000Z",
    catalogChunks: 0, progress: { current: 0, phase: "queued", total: 0 },
  };
  const input = { projectId: "project-a", jobId: "job-enqueue", repositoryIds: [], state };
  const expectedReceipt = {
    projectId: input.projectId, jobId: input.jobId, repositoryIds: [], state, createdOrder: "19",
  };
  const calls: Array<{ path: string; method: string }> = [];
  let body: unknown;
  const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
    const method = init?.method ?? "GET";
    calls.push({ path: String(url), method });
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${token}`);
    if (method === "POST") {
      expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-jobs");
      body = JSON.parse(String(init?.body));
      throw new Error("synthetic timeout after commit");
    }
    expect(String(url)).toBe("http://localhost:9090/internal/v1/projects/project-a/ai/index-jobs/job-enqueue");
    return Response.json(expectedReceipt);
  });
  expect(await client.enqueueAiIndexJob(input)).toBe(true);
  expect(body).toEqual({ ...input, repositoryIds: [] });
  expect(calls.map(({ method }) => method)).toEqual(["POST", "GET"]);

  let unavailableCalls = 0;
  const unavailable = new RustRunsReaderClient("http://localhost:9090", token, async (_url, init) => {
    unavailableCalls += 1;
    return init?.method === "POST" ? Promise.reject(new Error("synthetic pre-commit failure")) : new Response(null, { status: 404 });
  });
  expect(await unavailable.enqueueAiIndexJob({
    ...input,
    jobId: "job-missing",
    state: { ...state, id: "job-missing" },
  })).toBe(false);
  expect(unavailableCalls).toBe(2);

  let invalidCalls = 0;
  const invalid = new RustRunsReaderClient("http://localhost:9090", token, async () => {
    invalidCalls += 1;
    return Response.json({});
  });
  expect(await invalid.enqueueAiIndexJob({ ...input, state: { ...state, projectId: "project-b" } })).toBe(false);
  expect(invalidCalls).toBe(0);
});

describe("Rust retrieval scoring", () => {
  it("returns decoded values from the validated Rust receipt", async () => {
    const input = { projectId: "project-a", topK: 2, terms: [{ token: "a", idfBits: "3fef62f40794a7b9" }], chunks: [{ tokens: [], boost: 2 }, { tokens: [], boost: 1 }] };
    let relevanceReads = 0;
    const row = { index: 1, scoreBits: "3ff0000000000000", get relevanceBits() { relevanceReads++; return "3fe0000000000000"; } };
    const client = new RustRunsReaderClient("http://localhost:9090", token, async () => ({
      ok: true,
      json: async () => ({ projectId: "project-a", rows: [{ index: 0, scoreBits: "4000000000000000", relevanceBits: "3ff0000000000000" }, row] }),
    } as Response));
    expect(await client.scoreRetrieval(input)).toEqual([{ index: 0, relevance: 1 }, { index: 1, relevance: 0.5 }]);
    expect(relevanceReads).toBe(2);
  });
  it("validates exact bit receipts, scope, ties and failures", async () => {
    const input = { projectId: "project-a", topK: 2, terms: [{ token: "a", idfBits: "3fef62f40794a7b9" }], chunks: [{ tokens: [], boost: 2 }, { tokens: [], boost: 2 }] };
    let mode = "ok";
    const client = new RustRunsReaderClient("http://localhost:9090", token, async () => {
      if (mode === "error") throw new Error("unavailable");
      return Response.json({ projectId: mode === "foreign" ? "project-b" : "project-a", rows: mode === "malformed" ? [] : [
        { index: 0, scoreBits: "4000000000000000", relevanceBits: "3ff0000000000000" },
        { index: 1, scoreBits: "4000000000000000", relevanceBits: "3ff0000000000000" },
      ] });
    });
    expect(await client.scoreRetrieval(input)).toEqual([{ index: 0, relevance: 1 }, { index: 1, relevance: 1 }]);
    for (mode of ["foreign", "malformed", "error"]) expect(await client.scoreRetrieval(input)).toBeUndefined();
    expect(await client.scoreRetrieval({ ...input, terms: [{ token: "a", idfBits: "7ff0000000000000" }] })).toBeUndefined();
  });
});

const runPayload = {
  branch: null,
  endTime: "2026-12-16T10:01:00",
  environment: null,
  id: 7,
  name: "synthetic run",
  projectId: "proj-a",
  startTime: "2026-12-16T10:00:00",
  stats: {
    total: 10,
    passed: 4,
    failed: 2,
    skipped: 2,
    broken: 2,
    passRate: 40,
  },
  status: "completed",
  tags: null,
  uuid: null,
};

const resultsSnapshotPayload = {
  runId: 7,
  projectId: "proj-a",
  results: [{
    id: "result-current",
    uuid: "allure-source",
    name: "checkout",
    status: "failed",
    startTime: "2026-12-16T10:00:00+00:00",
    endTime: "2026-12-16T10:00:01+00:00",
    labels: [{ name: "ALLURE_ID", value: 42 }],
    parameters: [],
  }],
  steps: [{
    id: "step-1",
    testResultId: "result-current",
    parentStepId: null,
    name: "confirm",
    status: "failed",
    startTime: "2026-12-16T10:00:00+00:00",
    endTime: "2026-12-16T10:00:01+00:00",
    statusDetails: { message: "timeout", trace: "stack" },
    parameters: [],
  }],
  attachments: [
    { id: "legacy-1", name: "log", type: "text/plain", source: "log.txt", stepId: "step-1" },
    { id: "modern-1", name: "trace", type: "application/zip", source: "trace.zip", stepId: "step-1" },
  ],
  history: [
    {
      id: "result-current",
      uuid: "allure-source",
      name: "checkout",
      status: "failed",
      startTime: "2026-12-16T10:00:00+00:00",
      endTime: "2026-12-16T10:00:01+00:00",
      duration: 1000,
      testRunId: "7",
    },
    {
      id: "result-retry",
      uuid: "allure-source",
      name: "checkout",
      status: "passed",
      startTime: "2026-12-16T09:00:00+00:00",
      endTime: "2026-12-16T09:00:01+00:00",
      duration: 1000,
      testRunId: "6",
    },
  ],
};

describe("RustRunsReaderClient", () => {
  it("reads a project-scoped KB article and normalizes its dates and metadata", async () => {
    const article = { id: 29, projectId: "project-a", slug: "installation", title: "Install",
      content: "synthetic instructions", category: "setup", order: 3,
      generatedAt: "2026-12-17T09:00:00", indexVersion: null, metadata: { source: "synthetic" },
      createdAt: "2026-12-17T09:00:00", updatedAt: "2026-12-17T09:01:00" };
    let calls = 0;
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      calls++;
      expect(String(input)).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/kb/articles/installation");
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe(`Bearer ${token}`);
      return Response.json({ article });
    });
    const result = await client.getKnowledgeBaseArticle("project-a", "installation");
    expect(result).toMatchObject({ projectId: "project-a", slug: "installation", metadata: article.metadata,
      generatedAt: new Date(article.generatedAt).toISOString(), createdAt: new Date(article.createdAt).toISOString(),
      updatedAt: new Date(article.updatedAt).toISOString() });
    expect(calls).toBe(1);

    const missing = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ article: null }));
    expect(await missing.getKnowledgeBaseArticle("project-a", "missing")).toBeNull();
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ article: { ...article, projectId: "project-b" } }));
    expect(await foreign.getKnowledgeBaseArticle("project-a", "installation")).toBeUndefined();
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ article: { ...article, updatedAt: "invalid" } }));
    expect(await malformed.getKnowledgeBaseArticle("project-a", "installation")).toBeUndefined();
  });

  it("lists project-scoped KB articles with optional category and normalized dates", async () => {
    const articles = [
      { id: 29, projectId: "project-a", slug: "installation", title: "Install", content: "synthetic instructions",
        category: "setup", order: 3, generatedAt: "2026-12-17T09:00:00", indexVersion: null, metadata: { source: "synthetic" },
        createdAt: "2026-12-17T09:00:00", updatedAt: "2026-12-17T09:01:00" },
      { id: 30, projectId: "project-a", slug: "quick-start", title: "Quick start", content: "synthetic instructions",
        category: "setup", order: 4, generatedAt: "2026-12-17T09:00:00", indexVersion: null, metadata: { source: "synthetic" },
        createdAt: "2026-12-17T09:00:00", updatedAt: "2026-12-17T09:01:00" },
    ];
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe(`Bearer ${token}`);
      return Response.json({ articles });
    });
    const result = await client.listKnowledgeBaseArticles("project-a", "setup");
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/kb/articles?category=setup");
    expect(result?.map(({ createdAt, generatedAt, updatedAt }) => ({ createdAt, generatedAt, updatedAt }))).toEqual(
      articles.map(({ createdAt, generatedAt, updatedAt }) => ({
        createdAt: new Date(createdAt).toISOString(), generatedAt: new Date(generatedAt).toISOString(), updatedAt: new Date(updatedAt).toISOString(),
      })),
    );
    expect(result?.map(({ slug, order }) => ({ slug, order }))).toEqual([
      { slug: "installation", order: 3 }, { slug: "quick-start", order: 4 },
    ]);

    const unfiltered = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input) => {
      requestUrl = String(input);
      return Response.json({ articles: [] });
    });
    expect(await unfiltered.listKnowledgeBaseArticles("project-a", "")).toEqual([]);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/kb/articles");
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ articles: [{ ...articles[0], projectId: "project-b" }] }));
    expect(await foreign.listKnowledgeBaseArticles("project-a")).toBeUndefined();
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ articles: [{ ...articles[0], updatedAt: "invalid" }] }));
    expect(await malformed.listKnowledgeBaseArticles("project-a")).toBeUndefined();
  });

  it("reads project-scoped KB category counts without imposing a result order", async () => {
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe(`Bearer ${token}`);
      return Response.json({ categories: [{ category: "troubleshooting", count: 1 }, { category: "setup", count: 2 }] });
    });
    expect(await client.listKnowledgeBaseCategories("project-a")).toEqual([
      { category: "troubleshooting", count: 1 }, { category: "setup", count: 2 },
    ]);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/kb/categories");

    const empty = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ categories: [] }));
    expect(await empty.listKnowledgeBaseCategories("project-missing")).toEqual([]);
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ categories: [{ category: "setup", count: "2" }] }));
    expect(await malformed.listKnowledgeBaseCategories("project-a")).toBeUndefined();
  });

  it("reads a project-scoped KB status snapshot and normalizes its nullable latest fields", async () => {
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe(`Bearer ${token}`);
      return Response.json({ snapshot: {
        projectId: "project-a", articleCount: 2, lastGeneratedAt: "2026-12-17T09:00:00+00:00", indexVersion: null,
      } });
    });
    expect(await client.getKnowledgeBaseStatusSnapshot("project-a")).toEqual({
      articleCount: 2, lastGeneratedAt: "2026-12-17T09:00:00.000Z", indexVersion: null,
    });
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/kb/status-snapshot");

    const empty = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ snapshot: {
      projectId: "project-empty", articleCount: 0, lastGeneratedAt: null, indexVersion: null,
    } }));
    expect(await empty.getKnowledgeBaseStatusSnapshot("project-empty")).toEqual({
      articleCount: 0, lastGeneratedAt: null, indexVersion: null,
    });
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ snapshot: {
      projectId: "project-b", articleCount: 1, lastGeneratedAt: null, indexVersion: "fixture",
    } }));
    expect(await foreign.getKnowledgeBaseStatusSnapshot("project-a")).toBeUndefined();
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ snapshot: {
      projectId: "project-a", articleCount: 1.5, lastGeneratedAt: "invalid", indexVersion: 7,
    } }));
    expect(await malformed.getKnowledgeBaseStatusSnapshot("project-a")).toBeUndefined();
  });

  it("reads only a raw project-scoped coverage inventory and rejects malformed receipts", async () => {
    const raw = JSON.stringify({ projectId: "project-a", totalUnits: 1, units: [], generatedAt: null });
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
      return Response.json({ projectId: "project-a", value: raw });
    });
    expect(await client.getTestCoverageInventory("project-a")).toBe(raw);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/test-coverage/inventory");

    const missing = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-empty", value: null,
    }));
    expect(await missing.getTestCoverageInventory("project-empty")).toBeNull();
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-b", value: raw,
    }));
    expect(await foreign.getTestCoverageInventory("project-a")).toBeUndefined();
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", value: { unexpected: true },
    }));
    expect(await malformed.getTestCoverageInventory("project-a")).toBeUndefined();
    let called = false;
    const invalidProject = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      called = true;
      return Response.json({ projectId: "project:a", value: null });
    });
    expect(await invalidProject.getTestCoverageInventory("project:a")).toBeUndefined();
    expect(called).toBe(false);
  });

  it("reads only a raw project-scoped coverage recommendations and rejects malformed receipts", async () => {
    const raw = JSON.stringify({ projectId: "project-a", totalUnits: 1, units: [], generatedAt: null });
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
      return Response.json({ projectId: "project-a", value: raw });
    });
    expect(await client.getTestCoverageRecommendations("project-a")).toBe(raw);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/test-coverage/recommendations");

    const missing = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-empty", value: null,
    }));
    expect(await missing.getTestCoverageRecommendations("project-empty")).toBeNull();
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-b", value: raw,
    }));
    expect(await foreign.getTestCoverageRecommendations("project-a")).toBeUndefined();
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", value: { unexpected: true },
    }));
    expect(await malformed.getTestCoverageRecommendations("project-a")).toBeUndefined();
    let called = false;
    const invalidProject = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      called = true;
      return Response.json({ projectId: "project:a", value: null });
    });
    expect(await invalidProject.getTestCoverageRecommendations("project:a")).toBeUndefined();
    expect(called).toBe(false);
  });

  it("writes project-scoped coverage recommendations once and surfaces ambiguous failures", async () => {
    const value = JSON.stringify({ projectId: "project-a", generatedAt: "2026-12-19T00:00:00.000Z", items: [] });
    let requestUrl = "";
    let requestBody: unknown;
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("PUT");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
      requestBody = JSON.parse(String(init?.body));
      return new Response(null, { status: 204 });
    });
    await expect(client.setCoverageRecommendations("project-a", value)).resolves.toBeUndefined();
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/test-coverage/recommendations");
    expect(requestBody).toEqual({ projectId: "project-a", value });

    let calls = 0;
    const ambiguous = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      calls++;
      throw new Error("connection lost after dispatch");
    });
    await expect(ambiguous.setCoverageRecommendations("project-a", value)).rejects.toThrow("connection lost after dispatch");
    expect(calls).toBe(1);
    calls = 0;
    const invalidProject = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      calls++;
      return new Response(null, { status: 204 });
    });
    await expect(invalidProject.setCoverageRecommendations("project:a", value)).rejects.toThrow("Invalid project ID");
    expect(calls).toBe(0);
  });

  it("writes project-scoped coverage inventory once without retrying an ambiguous result", async () => {
    const value = JSON.stringify({ projectId: "project-a", indexedTestFiles: 1, totalUnits: 0, units: [], generatedAt: "2026-12-19T00:00:00.000Z" });
    let requestUrl = "";
    let requestBody: unknown;
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("PUT");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
      requestBody = JSON.parse(String(init?.body));
      return new Response(null, { status: 204 });
    });
    await expect(client.setCoverageInventory("project-a", value)).resolves.toBeUndefined();
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/test-coverage/inventory");
    expect(requestBody).toEqual({ projectId: "project-a", value });

    let calls = 0;
    const ambiguous = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      calls++;
      throw new Error("connection lost after dispatch");
    });
    await expect(ambiguous.setCoverageInventory("project-a", value)).rejects.toThrow("connection lost after dispatch");
    expect(calls).toBe(1);
  });

  it("rebuilds coverage inventory once and rejects a mismatched Rust receipt", async () => {
    const input = {
      projectId: "project-a",
      includeImportedRunResults: true,
      indexedTestFiles: 1,
      indexedTestUnitIds: ["login"],
      generatedAt: "2026-12-19T00:00:00.000Z",
      units: [{ unitId: "login", unitType: "api_endpoint" as const, moduleKey: "auth", displayName: "Login", isCritical: true, testKeywords: ["login"] }],
    };
    const inventory = {
      projectId: "project-a", indexedTestFiles: 1, totalUnits: 1, generatedAt: input.generatedAt,
      units: [{ unitId: "login", unitType: "api_endpoint" as const, moduleKey: "auth", displayName: "Login", isCritical: true,
        evidence: { codePresence: 1, indexedTestPresence: 1, testPresence: 1, executionFreshness: 0.8, executionStability: 0.9, assertionDepth: 0.5, incidentLink: 0 } }],
    };
    let calls = 0;
    let requestUrl = "";
    let requestBody: unknown;
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (inputUrl, init) => {
      calls++;
      requestUrl = String(inputUrl);
      requestBody = JSON.parse(String(init?.body));
      return Response.json(inventory);
    });
    await expect(client.rebuildCoverageInventory(input)).resolves.toEqual(inventory);
    expect(calls).toBe(1);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/test-coverage/inventory/rebuild");
    expect(requestBody).toEqual(input);

    const invalid = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ ...inventory, projectId: "project-b" }));
    await expect(invalid.rebuildCoverageInventory(input)).rejects.toThrow("invalid receipt");
  });

  it("reads a bounded project-scoped coverage aggregate and rejects invalid receipts", async () => {
    const aggregate = {
      weightedCoverageSum: 1.2,
      riskWeightSum: 2,
      confidenceWeightedSum: 1.4,
      totalUnits: 2,
      coveredUnits: 1,
    };
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
      return Response.json({ projectId: "project-a", aggregate });
    });
    expect(await client.getCoverageSummaryAggregate("project-a")).toEqual(aggregate);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/test-coverage/summary-aggregate");

    const empty = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-empty", aggregate: {
        weightedCoverageSum: 0, riskWeightSum: 0, confidenceWeightedSum: 0, totalUnits: 0, coveredUnits: 0,
      },
    }));
    expect(await empty.getCoverageSummaryAggregate("project-empty")).toEqual({
      weightedCoverageSum: 0, riskWeightSum: 0, confidenceWeightedSum: 0, totalUnits: 0, coveredUnits: 0,
    });
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", aggregate: { ...aggregate, weightedCoverageSum: 3 },
    }));
    expect(await malformed.getCoverageSummaryAggregate("project-a")).toBeUndefined();
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-b", aggregate,
    }));
    expect(await foreign.getCoverageSummaryAggregate("project-a")).toBeUndefined();
    const unavailable = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", aggregate: null,
    }));
    expect(await unavailable.getCoverageSummaryAggregate("project-a")).toBeUndefined();
    let called = false;
    const invalidProject = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      called = true;
      return Response.json({ projectId: "project:a", aggregate });
    });
    expect(await invalidProject.getCoverageSummaryAggregate("project:a")).toBeUndefined();
    expect(called).toBe(false);
  });

  it("reads ordered project-scoped coverage breakdown items and rejects invalid receipts", async () => {
    const evidence = {
      codePresence: 0, indexedTestPresence: 0, testPresence: 1, executionFreshness: 0,
      executionStability: 0, assertionDepth: 0, incidentLink: 0,
    };
    const breakdown = [{ unitId: "unit-a", displayName: "Unit A", moduleKey: "runs", effectiveCoverage: 0.3,
      riskWeight: 0.46, unitConfidence: 0.335, evidence }];
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
      return Response.json({ projectId: "project-a", breakdown });
    });
    expect(await client.getCoverageBreakdown("project-a")).toEqual(breakdown);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/test-coverage/breakdown");
    const empty = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-empty", breakdown: [],
    }));
    expect(await empty.getCoverageBreakdown("project-empty")).toEqual([]);
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", breakdown: [{ ...breakdown[0], effectiveCoverage: 1.1 }],
    }));
    expect(await malformed.getCoverageBreakdown("project-a")).toBeUndefined();
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-b", breakdown,
    }));
    expect(await foreign.getCoverageBreakdown("project-a")).toBeUndefined();
    const unavailable = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", breakdown: null,
    }));
    expect(await unavailable.getCoverageBreakdown("project-a")).toBeUndefined();
    let called = false;
    const invalidProject = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      called = true;
      return Response.json({ projectId: "project:a", breakdown });
    });
    expect(await invalidProject.getCoverageBreakdown("project:a")).toBeUndefined();
    expect(called).toBe(false);
  });

  it("reads ordered project-scoped module aggregates and rejects invalid receipts", async () => {
    const aggregates = [
      { moduleKey: "runs", coverageSum: 0.276, weightSum: 0.92, total: 2, covered: 0, confidenceSum: 0.67 },
      { moduleKey: "auth", coverageSum: 0.945, weightSum: 0.945, total: 1, covered: 1, confidenceSum: 0.895 },
    ];
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
      return Response.json({ projectId: "project-a", aggregates });
    });
    expect(await client.getCoverageModuleAggregates("project-a")).toEqual(aggregates);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/test-coverage/module-aggregates");

    const empty = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-empty", aggregates: [],
    }));
    expect(await empty.getCoverageModuleAggregates("project-empty")).toEqual([]);
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", aggregates: [{ ...aggregates[0]!, coverageSum: 2 }],
    }));
    expect(await malformed.getCoverageModuleAggregates("project-a")).toBeUndefined();
    const duplicates = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", aggregates: [aggregates[0], aggregates[0]],
    }));
    expect(await duplicates.getCoverageModuleAggregates("project-a")).toBeUndefined();
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-b", aggregates,
    }));
    expect(await foreign.getCoverageModuleAggregates("project-a")).toBeUndefined();
    const unavailable = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", aggregates: null,
    }));
    expect(await unavailable.getCoverageModuleAggregates("project-a")).toBeUndefined();
    let called = false;
    const invalidProject = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      called = true;
      return Response.json({ projectId: "project:a", aggregates });
    });
    expect(await invalidProject.getCoverageModuleAggregates("project:a")).toBeUndefined();
    expect(called).toBe(false);
  });

  it("reads project-scoped coverage gaps and rejects malformed rows", async () => {
    const gaps: RustCoverageGapItem[] = [
      { unitId: "critical", displayName: "Critical", moduleKey: "auth", effectiveCoverage: 0, riskWeight: 0.945,
        priority: "critical", reason: "No automated tests mapped; Marked as critical; Very low effective coverage" },
      { unitId: "medium", displayName: "Medium", moduleKey: "runs", effectiveCoverage: 0.3, riskWeight: 0.695,
        priority: "medium", reason: "Test source found, but no imported execution evidence; Marked as critical" },
    ];
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
      return Response.json({ projectId: "project-a", gaps });
    });
    expect(await client.getCoverageGaps("project-a")).toEqual(gaps);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/test-coverage/gaps");
    const empty = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-empty", gaps: [],
    }));
    expect(await empty.getCoverageGaps("project-empty")).toEqual([]);
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", gaps: [{ ...gaps[0]!, priority: "urgent" }],
    }));
    expect(await malformed.getCoverageGaps("project-a")).toBeUndefined();
    const invalidScore = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", gaps: [{ ...gaps[0]!, riskWeight: 2 }],
    }));
    expect(await invalidScore.getCoverageGaps("project-a")).toBeUndefined();
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-b", gaps,
    }));
    expect(await foreign.getCoverageGaps("project-a")).toBeUndefined();
    const unavailable = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", gaps: null,
    }));
    expect(await unavailable.getCoverageGaps("project-a")).toBeUndefined();
    let called = false;
    const invalidProject = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      called = true;
      return Response.json({ projectId: "project:a", gaps });
    });
    expect(await invalidProject.getCoverageGaps("project:a")).toBeUndefined();
    expect(called).toBe(false);
  });

  it("reads only a raw project-scoped KB generation job and rejects malformed receipts", async () => {
    const raw = JSON.stringify({ projectId: "project-a", totalUnits: 1, units: [], generatedAt: null });
    let requestUrl = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      requestUrl = String(input);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe("Bearer " + token);
      return Response.json({ projectId: "project-a", value: raw });
    });
    expect(await client.getKbGenerationJob("project-a")).toBe(raw);
    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/project-a/kb/generation-job");

    const missing = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-empty", value: null,
    }));
    expect(await missing.getKbGenerationJob("project-empty")).toBeNull();
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-b", value: raw,
    }));
    expect(await foreign.getKbGenerationJob("project-a")).toBeUndefined();
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      projectId: "project-a", value: { unexpected: true },
    }));
    expect(await malformed.getKbGenerationJob("project-a")).toBeUndefined();
    let called = false;
    const invalidProject = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => {
      called = true;
      return Response.json({ projectId: "project:a", value: null });
    });
    expect(await invalidProject.getKbGenerationJob("project:a")).toBeUndefined();
    expect(called).toBe(false);
  });

  it("normalizes native chat CRUD responses and preserves the internal bearer contract", async () => {
    const conversation = { id: 31, title: "New Chat", userId: 7, projectId: null,
      createdAt: "2026-12-17T10:00:00", updatedAt: "2026-12-17T10:00:00" };
    const message = { id: 41, conversationId: 31, role: "user", content: "synthetic question",
      codeReferences: null, tokenUsage: null, model: null, createdAt: "2026-12-17T10:01:00" };
    const expectedActions = ["list", "create", "get", "title", "messages", "add-message", "delete-message", "delete"];
    const results: unknown[] = [
      [conversation], conversation, { ...conversation, messages: [message] },
      { ...conversation, title: "Synthetic title", updatedAt: "2026-12-17T10:02:00" },
      [message], message, { exists: true, deleted: true }, { id: 31 },
    ];
    let calls = 0;
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      const action = expectedActions[calls];
      expect(String(input)).toBe(`http://127.0.0.1:7801/internal/v1/chat/${action}`);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe(`Bearer ${token}`);
      expect(JSON.parse(String(init?.body)).userId).toBe(7);
      return Response.json({ result: results[calls++] });
    });

    const listed = await client.listChatConversations(7);
    expect(listed[0].createdAt).toBe(new Date(conversation.createdAt).toISOString());
    const created = await client.createChatConversation(7);
    expect(created.projectId).toBeNull();
    const loaded = await client.getChatConversation(7, 31);
    expect(loaded.messages).toMatchObject([{ content: message.content, createdAt: new Date(message.createdAt).toISOString() }]);
    expect((await client.updateChatConversationTitle(7, 31, "Synthetic title")).title).toBe("Synthetic title");
    expect((await client.listChatMessages(7, 31))[0]?.role).toBe("user");
    expect((await client.addChatMessage(7, 31, "user", "synthetic question")).content).toBe("synthetic question");
    await client.deleteChatMessage(7, 41);
    await client.deleteChatConversation(7, 31);
    expect(calls).toBe(expectedActions.length);
  });

  it("preserves Rust chat authorization errors and rejects malformed post-dispatch results", async () => {
    const notFound = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      error: { code: "CONVERSATION_NOT_FOUND", message: "Conversation not found" },
    }, { status: 404 }));
    await expect(notFound.getChatConversation(7, 404)).rejects.toMatchObject({ status: 404, code: "CONVERSATION_NOT_FOUND" });
    const forbidden = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      error: { code: "FORBIDDEN", message: "Access denied" },
    }, { status: 403 }));
    await expect(forbidden.deleteChatMessage(7, 41)).rejects.toMatchObject({ status: 403, code: "FORBIDDEN" });
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      result: { id: 31, title: "New Chat", userId: 7, projectId: null, createdAt: "invalid", updatedAt: "invalid" },
    }));
    await expect(malformed.getChatConversation(7, 31)).rejects.toThrow("Invalid Rust chat get response after dispatch");
  });

  it("normalizes an authorized rerun status write and rejects a foreign success without retry", async () => {
    const id = "a1000000-0000-4000-8000-000000000001";
    const row = { jobId: id, projectId: "proj-a", parentRunId: 7, childRunId: 8,
      status: "running", framework: "playwright", executionMode: "agent", selectionMode: "single",
      selectors: [], createdAt: "2026-12-17T09:00:00", updatedAt: "2026-12-17T10:00:00",
      startedAt: "2026-12-17T10:00:00", completedAt: null, message: "", metadata: { private: true } };
    let calls = 0;
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      calls++;
      expect(String(input)).toBe(`http://127.0.0.1:7801/internal/v1/projects/proj-a/reruns/${id.toUpperCase()}/status`);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe(`Bearer ${token}`);
      expect(JSON.parse(String(init?.body))).toEqual({ status: "running", childRunId: "8",
        timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone });
      return Response.json(calls === 1 ? row : { ...row, projectId: "foreign" });
    });
    const update = () => client.updateRerunStatus("proj-a", id.toUpperCase(), { status: "running", childRunId: 8 });
    const response = await update();
    expect(response).toMatchObject({ jobId: id, childRunId: 8, startedAt: new Date(row.startedAt).toISOString() });
    expect(response).not.toHaveProperty("message");
    expect(response).not.toHaveProperty("metadata");
    await expect(update()).rejects.toThrow("Invalid Rust rerun status response after dispatch");
    expect(calls).toBe(2);
  });

  it("cancels a rerun with the caller identity and preserves dispatch errors", async () => {
    const id = "a1000000-0000-4000-8000-000000000001";
    const row = { jobId: id, projectId: "proj-a", parentRunId: 7, childRunId: null,
      status: "canceled", framework: "playwright", executionMode: "agent", selectionMode: "single",
      selectors: [], createdAt: "2026-12-17T09:00:00", updatedAt: "2026-12-17T10:00:00",
      startedAt: null, completedAt: "2026-12-17T10:00:00", message: "Canceled by owner-7" };
    let calls = 0;
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      calls++;
      expect(String(input)).toBe(`http://127.0.0.1:7801/internal/v1/projects/proj-a/reruns/${id}/cancel`);
      expect(init?.method).toBe("POST");
      expect(new Headers(init?.headers).get("authorization")).toBe(`Bearer ${token}`);
      expect(JSON.parse(String(init?.body))).toEqual({ requestedByUserId: "owner-7",
        timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone });
      return Response.json(row);
    });
    const response = await client.cancelRerunJob("proj-a", id, "owner-7");
    expect(response).toMatchObject({ jobId: id, status: "canceled", message: "Canceled by owner-7",
      completedAt: new Date(row.completedAt).toISOString() });
    expect(calls).toBe(1);

    const invalidState = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      error: { code: "RERUN_INVALID_STATE", message: "Cannot cancel rerun job in status 'completed'" },
    }, { status: 400 }));
    await expect(invalidState.cancelRerunJob("proj-a", id, "owner-7"))
      .rejects.toThrow("Cannot cancel rerun job in status 'completed'");

    const notFound = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({
      error: { code: "RERUN_NOT_FOUND", message: "Rerun job not found" },
    }, { status: 404 }));
    await expect(notFound.cancelRerunJob("proj-a", id, "owner-7")).rejects.toThrow("Rerun job not found");
  });

  it("reads scoped rerun jobs without exposing private columns and rejects foreign jobs", async () => {
    const row = { jobId: "job-1", projectId: "proj-a", parentRunId: 7, childRunId: null, status: "queued", framework: "playwright", executionMode: "agent", selectionMode: "single", selectors: [], createdAt: "2026-12-17T10:00:00", updatedAt: "2026-12-17T10:00:00", startedAt: null, completedAt: null, message: null, requestedByUserId: "secret", metadata: { private: true } };
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json(row));
    const result = await client.getRerunJob("proj-a", "job-1");
    expect(result?.createdAt).toBe(new Date(row.createdAt).toISOString());
    expect(result).not.toHaveProperty("requestedByUserId");
    expect(result).not.toHaveProperty("metadata");
    expect(await client.getRerunJob("proj-b", "job-1")).toBeUndefined();
    expect(await client.getRerunJob("proj-a", "job-2")).toBeUndefined();
  });
  it("validates registry project, status, nullable fields and local timestamps", async () => {
    const row = { id: "id", projectId: "proj-a", testCaseId: "1", testIdentity: "test", testName: null, status: "claimed", reservedBy: null, claimedAt: null, lastSeenAt: "2026-12-17T10:00:00", conflictCount: 0, lastConflictingIdentity: null, lastConflictingName: null, lastConflictAt: null, createdAt: "2026-12-17T10:00:00", updatedAt: "2026-12-17T10:00:00" };
    let url = ""; let authorization = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      url = String(input); authorization = new Headers(init?.headers).get("authorization") ?? ""; return Response.json([row]);
    });
    const result = await client.getTestCaseIds("proj-a", "claimed");
    expect(url).toBe("http://127.0.0.1:7801/internal/v1/projects/proj-a/test-case-ids?status=claimed");
    expect(authorization).toBe("Bearer " + token);
    expect(result?.[0].lastSeenAt.toJSON()).toBe(new Date(row.lastSeenAt).toJSON());
    expect(result?.[0].claimedAt).toBeNull();
    const foreign = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json([{ ...row, projectId: "other" }]));
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json([{ ...row, updatedAt: "invalid" }]));
    expect(await foreign.getTestCaseIds("proj-a")).toBeUndefined();
    expect(await malformed.getTestCaseIds("proj-a")).toBeUndefined();
  });
  it("reads the fixed branding logo setting and rejects oversized or malformed Rust receipts", async () => {
    let url = "";
    let authorization = "";
    const client = new RustRunsReaderClient("http://127.0.0.1:7801", token, async (input, init) => {
      url = String(input);
      authorization = new Headers(init?.headers).get("authorization") ?? "";
      return Response.json({ value: "data:image/svg+xml;base64,synthetic", tooLarge: false });
    });
    expect(await client.getBrandingLogoSetting()).toBe("data:image/svg+xml;base64,synthetic");
    expect(url).toBe("http://127.0.0.1:7801/internal/v1/settings/branding-logo");
    expect(authorization).toBe("Bearer " + token);

    const absent = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ value: null, tooLarge: false }));
    expect(await absent.getBrandingLogoSetting()).toBeNull();
    const oversized = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ value: null, tooLarge: true }));
    expect(await oversized.getBrandingLogoSetting()).toBeUndefined();
    const malformed = new RustRunsReaderClient("http://127.0.0.1:7801", token, async () => Response.json({ value: 3, tooLarge: false }));
    expect(await malformed.getBrandingLogoSetting()).toBeUndefined();
  });
  it("normalizes internal run data to the existing Bun contract", async () => {
    let requestUrl = "";
    let authorization = "";
    const client = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async (input, init) => {
        requestUrl = String(input);
        authorization = new Headers(init?.headers).get("authorization") ?? "";
        return Response.json(runPayload);
      },
    );

    const run = await client.getTestRun("7tail", "proj-a");

    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/proj-a/runs/7");
    expect(authorization).toBe("Bearer " + token);
    expect(run?.id).toBe(7);
    expect(run?.tags).toEqual([]);
    expect(run?.startTime?.toISOString()).toBe(new Date(runPayload.startTime).toISOString());
    expect(run?.endTime?.toISOString()).toBe(new Date(runPayload.endTime).toISOString());
  });

  it("requests a filtered run list and normalizes each item", async () => {
    let requestUrl = "";
    const client = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async (input) => {
        requestUrl = String(input);
        return Response.json({ items: [runPayload], total: 1, page: 2, limit: 5 });
      },
    );

    const result = await client.getTestRuns("proj-a", {
      page: 2,
      limit: 5,
      status: "completed",
      search: "smoke test",
      dateFrom: "2026-12-01T00:00:00Z",
      sortBy: "name",
      sortOrder: "asc",
    });

    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/proj-a/runs?page=2&limit=5&status=completed&search=smoke+test&dateFrom=2026-12-01T00%3A00%3A00Z&sortBy=name&sortOrder=asc");
    expect(result?.items).toHaveLength(1);
    expect(result?.items[0].startTime?.toISOString()).toBe(new Date(runPayload.startTime).toISOString());
    expect(result?.page).toBe(2);
    expect(result?.limit).toBe(5);
  });
  it("falls back if the Rust response crosses the requested project or run boundary", async () => {
    const otherProject = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async () => Response.json({ ...runPayload, projectId: "proj-b" }),
    );
    const otherRun = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async () => Response.json({ ...runPayload, id: 8 }),
    );

    expect(await otherProject.getTestRun(7, "proj-a")).toBeUndefined();
    expect(await otherRun.getTestRun(7, "proj-a")).toBeUndefined();
  });

  it("rejects a run list containing another project's data", async () => {
    const client = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async () => Response.json({ items: [{ ...runPayload, projectId: "proj-b" }], total: 1, page: 1, limit: 10 }),
    );

    expect(await client.getTestRuns("proj-a", { page: 1, limit: 10 })).toBeUndefined();
  });
  it("returns undefined on a failed response so the caller can use Bun fallback", async () => {
    const client = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async () => new Response("unavailable", { status: 503 }),
    );

    expect(await client.getTestRun(7, "proj-a")).toBeUndefined();
  });

  it("returns undefined if the response does not match the run contract", async () => {
    const client = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async () => Response.json({ id: 7, name: "bad payload" }),
    );

    expect(await client.getTestRun(7, "proj-a")).toBeUndefined();
  });

  it("reads a complete results snapshot and normalizes timestamp formats", async () => {
    let requestUrl = "";
    let authorization = "";
    const client = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async (input, init) => {
        requestUrl = String(input);
        authorization = new Headers(init?.headers).get("authorization") ?? "";
        return Response.json(resultsSnapshotPayload);
      },
    );

    const snapshot = await client.getResultsSnapshot("proj-a", 7);

    expect(requestUrl).toBe("http://127.0.0.1:7801/internal/v1/projects/proj-a/runs/7/results-snapshot");
    expect(authorization).toBe("Bearer " + token);
    expect(snapshot?.results[0]?.startTime).toBe("2026-12-16T10:00:00.000Z");
    expect(snapshot?.steps[0]?.endTime).toBe("2026-12-16T10:00:01.000Z");
    expect(snapshot?.history[1]?.startTime).toBe("2026-12-16T09:00:00.000Z");
    expect(snapshot?.attachments.map(({ id }) => id)).toEqual(["legacy-1", "modern-1"]);
  });

  it("rejects snapshots crossing the requested project or run boundary", async () => {
    const otherProject = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async () => Response.json({ ...resultsSnapshotPayload, projectId: "proj-b" }),
    );
    const otherRun = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async () => Response.json({ ...resultsSnapshotPayload, runId: 8 }),
    );
    const unavailable = new RustRunsReaderClient(
      "http://127.0.0.1:7801",
      token,
      async () => new Response("unavailable", { status: 503 }),
    );

    expect(await otherProject.getResultsSnapshot("proj-a", 7)).toBeUndefined();
    expect(await otherRun.getResultsSnapshot("proj-a", 7)).toBeUndefined();
    expect(await unavailable.getResultsSnapshot("proj-a", 7)).toBeUndefined();
  });
});



describe("Rust rerun creation", () => {
  it("sends scoped fields and rejects an invalid response without retry", async () => {
    let calls = 0;
    const client = new RustRunsReaderClient("http://localhost:9090", token, async (input, init) => {
      calls++;
      expect(String(input)).toContain("/projects/project-a/reruns");
      expect(init?.method).toBe("POST");
      expect(JSON.parse(String(init?.body)).projectId).toBe("project-a");
      return Response.json({ id: "bad" });
    });
    await expect(client.createRerunJob({ projectId: "project-a" })).rejects.toThrow("Invalid Rust rerun creation response");
    expect(calls).toBe(1);
  });
});


describe("Rust notification history", () => {
  it("validates scope, dates and nullable fields and falls back for bad filters", async () => {
    let calls = 0;
    const row = { id: "id", projectId: "project-a", event: "run-failed", destinationId: "d", destinationType: "webhook", status: "failed", attempt: 1, dedupeKey: "k", runId: 7, responseCode: null, requestPayload: null, responseBody: null, errorMessage: null, triggeredBy: "run-completion", deliveredAt: null, createdAt: "2026-12-17T10:00:00" };
    const client = new RustRunsReaderClient("http://localhost:9090", token, async () => { calls++; return Response.json([row]); });
    const result = await client.getNotificationHistory("project-a", { limit: 50, runId: "0x7" });
    expect(result?.[0]?.createdAt).toBe(new Date(row.createdAt).toISOString() as any);
    expect(result?.[0]?.runId).toBe(7);
    expect(await client.getNotificationHistory("project-b", { limit: 50 })).toBeUndefined();
    expect(await client.getNotificationHistory("project-a", { limit: -1 })).toBeUndefined();
    expect(await client.getNotificationHistory("project-a", { limit: 50, runId: "bad" })).toBeUndefined();
    expect(calls).toBe(2);
  });
});


describe("Rust notification writer", () => {
  it("does not retry an ambiguous write failure", async () => {
    let calls = 0;
    const client = new RustRunsReaderClient("http://localhost:9090", token, async (url, init) => {
      calls++; expect(String(url)).toContain("/projects/project-a/notification-deliveries");
      expect(init?.method).toBe("POST"); throw new Error("timeout after possible commit");
    });
    await expect(client.createNotificationDelivery({ projectId: "project-a" })).rejects.toThrow();
    expect(calls).toBe(1);
  });
});


describe("Rust notification rules", () => {
  it("reads scoped raw text and never retries ambiguous writes", async () => {
    let calls = 0;
    const client = new RustRunsReaderClient("http://localhost:9090", token, async (_url, init) => {
      calls++;
      if (init?.method === "PUT") throw new Error("ambiguous timeout");
      return Response.json({ projectId: "project-a", value: "{bad" });
    });
    expect(await client.getNotificationRules("project-a")).toBe("{bad");
    expect(await client.getNotificationRules("project-b")).toBeUndefined();
    await expect(client.setNotificationRules("project-a", "{}")).rejects.toThrow();
    expect(calls).toBe(3);
  });
});


describe("Rust notification event selection", () => {
  it("sends only normalized event inputs and rejects foreign or malformed responses", async () => {
    let calls = 0;
    const client = new RustRunsReaderClient("http://localhost:9090", token, async (_url, init) => {
      calls++;
      expect(JSON.parse(String(init?.body))).toEqual({ projectId: "project-a", events: ["run-broken", "run-completion"], failed: 2, broken: 1 });
      return Response.json(calls === 1 ? { projectId: "project-a", event: "run-broken" } : { projectId: "foreign", event: "run-broken" });
    });
    const args = ["project-a", ["run-broken", "run-completion"], 2, 1] as const;
    expect(await client.selectNotificationEvent(args[0], [...args[1]], args[2], args[3])).toBe("run-broken");
    expect(await client.selectNotificationEvent(args[0], [...args[1]], args[2], args[3])).toBeUndefined();
    expect(await client.selectNotificationEvent("project-a", ["run-completion"], NaN, 0)).toBeUndefined();
    expect(calls).toBe(2);
  });
});


describe("Rust Allure scalars", () => {
  it("validates synthetic label ordering and duplicate handling", async () => {
    const input = { filename: "a-result.json", uuid: "bad", name: "", status: false, fallbackUuid: "11111111-1111-4111-8111-111111111111", labelCandidates: [{ name: "TESTCASEID", value: "existing", isString: true }], syntheticLabels: { sourceUuid: "bad", testCaseId: "42" } };
    let valid = true;
    const client = new RustRunsReaderClient("http://localhost:9090", token, async () => Response.json({ projectId: "project-a", items: [{ filename: input.filename, uuid: input.fallbackUuid, originalUuid: "bad", name: "a", status: "unknown", labels: valid
      ? [{ name: "TESTCASEID", value: "existing" }, { name: "allureUuid", value: "bad" }]
      : [{ name: "TESTCASEID", value: "existing" }, { name: "allureUuid", value: "bad" }, { name: "testCaseId", value: "42" }] }] }));
    expect((await client.normalizeAllureScalars("project-a", [input]))?.[0]?.labels).toHaveLength(2);
    valid = false;
    expect(await client.normalizeAllureScalars("project-a", [input])).toBeUndefined();
  });
  it("checks ordered normalized labels and rejects incorrect values", async () => {
    const input = { filename: "a-result.json", uuid: "bad", name: "", status: false, fallbackUuid: "11111111-1111-4111-8111-111111111111", labelCandidates: [
      null, { name: " suite ", value: '{"z":1,"a":2}', isString: false }, { name: "blank", value: " ", isString: true }, { name: "zero", value: "0", isString: false },
    ] };
    let valid = true;
    const client = new RustRunsReaderClient("http://localhost:9090", token, async () => Response.json({ projectId: "project-a", items: [{
      filename: input.filename, uuid: input.fallbackUuid, originalUuid: "bad", name: "a", status: "unknown",
      labels: valid ? [{ name: "suite", value: '{"z":1,"a":2}' }, { name: "zero", value: "0" }] : [{ name: "suite", value: '{"a":2,"z":1}' }],
    }] }));
    expect((await client.normalizeAllureScalars("project-a", [input]))?.[0]?.labels).toHaveLength(2);
    valid = false;
    expect(await client.normalizeAllureScalars("project-a", [input])).toBeUndefined();
  });
  it("validates identity precedence and rejects a mismatched receipt", async () => {
    const cases = [
      { labels: [{ name: " VERIQORN.TEST.IDENTITY ", value: " chosen " }], historyId: " history ", fullName: "full", expected: "chosen" },
      { labels: [], historyId: " ", fullName: " full ", expected: "full" },
      { labels: [], historyId: null, fullName: null, expected: "a" },
    ];
    for (const item of cases) {
      const input = { filename: "a-result.json", uuid: "bad", name: "", status: false, fallbackUuid: "11111111-1111-4111-8111-111111111111", identityContext: { labels: item.labels, historyId: item.historyId, fullName: item.fullName } };
      let valid = true;
      const client = new RustRunsReaderClient("http://localhost:9090", token, async () => Response.json({
        projectId: "project-a", items: [{ filename: input.filename, uuid: input.fallbackUuid, originalUuid: "bad", name: "a", status: "unknown", testIdentity: valid ? item.expected : "wrong" }],
      }));
      expect((await client.normalizeAllureScalars("project-a", [input]))?.[0]?.testIdentity).toBe(item.expected);
      valid = false;
      expect(await client.normalizeAllureScalars("project-a", [input])).toBeUndefined();
    }
  });
  it("validates batch ordering and falls back on incorrect output", async () => {
    const input = { filename: "a-result.json", uuid: "bad", name: "", status: false, fallbackUuid: "11111111-1111-4111-8111-111111111111" };
    let calls = 0;
    const client = new RustRunsReaderClient("http://localhost:9090", token, async (_url, init) => {
      calls++;
      expect(JSON.parse(String(init?.body))).toEqual({ projectId: "project-a", inputs: [input] });
      return Response.json({ projectId: "project-a", items: [{ filename: calls === 1 ? input.filename : "other", uuid: input.fallbackUuid, originalUuid: "bad", name: "a", status: "unknown" }] });
    });
    expect((await client.normalizeAllureScalars("project-a", [input]))?.[0]?.name).toBe("a");
    expect(await client.normalizeAllureScalars("project-a", [input])).toBeUndefined();
    expect(await client.normalizeAllureScalars("project-a", Array(65).fill(input))).toBeUndefined();
    expect(calls).toBe(2);
  });
});


describe("Rust notification message client", () => {
  it("validates project and event and falls back on errors", async () => {
    const input = { name: "Тест 測試", status: "failed", passed: "undefined", total: "2", failed: "1", broken: "0", skipped: "0", branch: null, environment: null };
    let calls = 0;
    const client = new RustRunsReaderClient("http://localhost:9090", token, async (_url, init) => {
      calls++; expect(JSON.parse(String(init?.body))).toEqual({ projectId: "p", event: "run-failed", ...input });
      if (calls === 3) throw new Error("timeout");
      return Response.json({ projectId: calls === 1 ? "p" : "other", event: "run-failed", title: "Тест 測試", message: "статус 完了" });
    });
    expect(await client.composeNotificationMessage("p", "run-failed", input)).toEqual({ title: "Тест 測試", message: "статус 完了" });
    expect(await client.composeNotificationMessage("p", "run-failed", input)).toBeUndefined();
    expect(await client.composeNotificationMessage("p", "run-failed", input)).toBeUndefined();
  });
});
