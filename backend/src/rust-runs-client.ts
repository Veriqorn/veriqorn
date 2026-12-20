import type { TestResult } from "./entities/test-result.entity";
import type { ApiKey as ApiKeyRow } from "./entities/api-key.entity";
import type { ExtensionFailureAnalysisWrite, ExtensionParsedFailureAnalysis, IndexJobTerminalRequest, IndexJobTerminalReceipt } from "@veriqorn/extension-sdk";
import type { TestStep } from "./entities/test-step.entity";
import type { AllureAttachmentReference, AllureInlineContent, AllureObjectMetadata, AllureResultAttachment, AllureScalarInput, AllureScalarOutput } from "./domain/allure-import";
import { composeAllureLabels, normalizePreparedAllureLabels, resolveAllureIdentity } from "./domain/allure-import";
import { apiKeySchema, projectRoleSchema, projectSchema, runSchema, runsListResponseSchema, type ApiKey as ApiKeyView, type Project as ProjectView } from "@veriqorn/contracts";
import { z } from "zod";
import type { TestRerunJob } from "./entities/test-rerun-job.entity";
import type { NotificationDelivery } from "./entities/notification-delivery.entity";
import { TestRun } from "./entities/test-run.entity";
import type { RunAttachment, RustRunResultsSnapshot } from "./domain/test-results-query";
import type { RerunDispatchWrite, TestRerunJobResponse, UpdateTestRerunJobStatusInput } from "./domain/reruns";
import { HttpError } from "./errors";
import type { AuthUser } from "./http";
import type { ProjectRole } from "./entities/project-membership.entity";
import type { ProjectMemberResult } from "./domain/project-access";
import type { ProjectDetails, ProjectInsert } from "./domain/projects";
import type { TestCaseIdRegistry, TestCaseIdRegistryStatus } from "./entities/test-case-id-registry.entity";
import { createHash } from "node:crypto";

type FetchLike = (input: string | URL | Request, init?: RequestInit) => Promise<Response>;

const userAccessReportSchema = z.object({
  actorId: z.number().int(), userId: z.number().int().nullable(),
  users: z.array(z.object({
    userId: z.number().int(), userName: z.string(), userEmail: z.string(),
    platformRole: z.enum(["admin", "user", "kb_viewer"]),
    memberships: z.array(z.object({
      projectId: z.string(), projectName: z.string(), projectRole: projectRoleSchema, isArchived: z.boolean(),
    })),
  })),
});

type RunListOptions = {
  page?: number;
  limit?: number;
  status?: string;
  search?: string;
  dateFrom?: string;
  dateTo?: string;
  sortBy?: string;
  sortOrder?: "asc" | "desc";
};

const isRecord = (value: unknown): value is Record<string, unknown> =>
  Boolean(value) && typeof value === "object" && !Array.isArray(value);

const stableJsonStringify = (value: unknown): string => {
  if (Array.isArray(value)) return `[${value.map(stableJsonStringify).join(",")}]`;
  if (isRecord(value)) {
    return `{${Object.keys(value).sort().map((key) => `${JSON.stringify(key)}:${stableJsonStringify(value[key])}`).join(",")}}`;
  }
  return JSON.stringify(value) ?? "undefined";
};

const MAX_TERMINAL_CATALOG_BYTES = 8 * 1024 * 1024;
const MAX_CATALOG_PAIR_RESPONSE_BYTES = 4 * MAX_TERMINAL_CATALOG_BYTES + 1024;
const MAX_TERMINAL_STATE_BYTES = 64 * 1024;
const MAX_TERMINAL_BODY_BYTES = 4 * MAX_TERMINAL_CATALOG_BYTES + 2 * MAX_TERMINAL_STATE_BYTES;

const terminalText = (value: unknown, maxBytes: number): value is string =>
  typeof value === "string" && value.length <= maxBytes && Buffer.byteLength(value) <= maxBytes
  && !value.includes("\0") && !/[\uD800-\uDFFF]/u.test(value);

const validTerminalPath = (projectId: string, jobId: string): boolean =>
  terminalText(projectId, 64) && projectId.length > 0 && !projectId.includes(":")
  && terminalText(jobId, 128) && jobId.length > 0
  && projectId !== "." && projectId !== ".." && jobId !== "." && jobId !== "..";

const terminalCounter = (value: unknown): value is string =>
  typeof value === "string" && /^[1-9][0-9]{0,18}$/.test(value) && BigInt(value) <= 9223372036854775807n;

const readBoundedJson = async (response: Response, maxBytes: number): Promise<unknown | undefined> => {
  const contentLengthHeader = response.headers.get("content-length");
  let declaredBytes: number | undefined;
  if (contentLengthHeader !== null) {
    if (!/^(0|[1-9][0-9]*)$/.test(contentLengthHeader)) return undefined;
    declaredBytes = Number(contentLengthHeader);
    if (!Number.isSafeInteger(declaredBytes) || declaredBytes > maxBytes) {
      await response.body?.cancel().catch(() => undefined);
      return undefined;
    }
  }
  const reader = response.body?.getReader();
  if (!reader) return undefined;
  const chunks: Uint8Array[] = [];
  let totalBytes = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      totalBytes += value.byteLength;
      if (totalBytes > maxBytes) {
        await reader.cancel().catch(() => undefined);
        return undefined;
      }
      chunks.push(value);
    }
    const contentEncoding = response.headers.get("content-encoding");
    if (declaredBytes !== undefined && (!contentEncoding || contentEncoding === "identity") && declaredBytes !== totalBytes) {
      return undefined;
    }
    const body = new Uint8Array(totalBytes);
    let offset = 0;
    for (const chunk of chunks) {
      body.set(chunk, offset);
      offset += chunk.byteLength;
    }
    const text = new TextDecoder("utf-8", { fatal: true }).decode(body);
    return JSON.parse(text) as unknown;
  } catch {
    await reader.cancel().catch(() => undefined);
    return undefined;
  } finally {
    reader.releaseLock();
  }
};

const validCatalogGeneratedAt = (value: unknown): value is string =>
  typeof value === "string" && value.length > 0 && Buffer.byteLength(value) <= 64;

const validCatalogRepositoryIds = (value: unknown): value is string[] =>
  Array.isArray(value) && value.every((repositoryId) => typeof repositoryId === "string");

const parseCatalogPair = (summaryRaw: string, fullRaw: string): boolean => {
  if (Buffer.byteLength(summaryRaw) > MAX_TERMINAL_CATALOG_BYTES || Buffer.byteLength(fullRaw) > MAX_TERMINAL_CATALOG_BYTES) return false;
  let summary: unknown;
  let full: unknown;
  try {
    summary = JSON.parse(summaryRaw) as unknown;
    full = JSON.parse(fullRaw) as unknown;
  } catch { return false; }
  if (!isRecord(summary) || !validCatalogGeneratedAt(summary.generatedAt)
    || !validCatalogRepositoryIds(summary.repositoryIds)
    || typeof summary.chunkCount !== "number" || !Number.isSafeInteger(summary.chunkCount) || summary.chunkCount < 0
    || !isRecord(full) || !validCatalogGeneratedAt(full.generatedAt)
    || !validCatalogRepositoryIds(full.repositoryIds) || !Array.isArray(full.chunks)) return false;
  const repositoryIds = full.repositoryIds;
  const validChunks = full.chunks.every((chunk) => isRecord(chunk)
    && typeof chunk.repositoryId === "string" && repositoryIds.includes(chunk.repositoryId)
    && typeof chunk.filePath === "string" && typeof chunk.content === "string"
    && typeof chunk.chunkIndex === "number" && Number.isSafeInteger(chunk.chunkIndex) && chunk.chunkIndex >= 0
    && Array.isArray(chunk.tokens) && chunk.tokens.every((token) => typeof token === "string"));
  return validChunks
    && summary.generatedAt === full.generatedAt
    && summary.repositoryIds.length === repositoryIds.length
    && summary.repositoryIds.every((repositoryId, index) => repositoryId === repositoryIds[index])
    && summary.chunkCount === full.chunks.length;
};

// Capture only data properties once. Fixed-depth validation rejects cycles, accessors,
// and custom JSON serialization without running caller code through JSON.stringify.
const terminalRecord = (value: unknown, allowed: readonly string[]): Record<string, unknown> | undefined => {
  if (!isRecord(value)) return undefined;
  const prototype = Object.getPrototypeOf(value);
  if ((prototype !== null && prototype !== Object.prototype) || "toJSON" in value) return undefined;
  const descriptors = Object.getOwnPropertyDescriptors(value);
  const record: Record<string, unknown> = Object.create(null);
  for (const key of Reflect.ownKeys(descriptors)) {
    if (typeof key !== "string" || !allowed.includes(key)) return undefined;
    const descriptor = descriptors[key]!;
    if (!("value" in descriptor) || !descriptor.enumerable) return undefined;
    if (descriptor.value !== undefined) record[key] = descriptor.value;
  }
  return record;
};

const terminalTimestamp = (value: unknown): boolean => {
  if (typeof value !== "string" || !/^(?!0000)[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}Z$/.test(value)) return false;
  const date = new Date(value);
  return Number.isFinite(date.getTime()) && date.toISOString() === value;
};

const terminalCount = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && !Object.is(value, -0);

const terminalSnapshot = (value: unknown, projectId: string, jobId: string, status: IndexJobTerminalRequest["status"]) => {
  const state = terminalRecord(value, ["projectId", "id", "status", "startedAt", "finishedAt", "catalogChunks", "message", "progress"]);
  if (!state || state.projectId !== projectId || state.id !== jobId || state.status !== status
    || !terminalTimestamp(state.startedAt) || !terminalTimestamp(state.finishedAt) || !terminalCount(state.catalogChunks)
    || (state.message !== undefined && !terminalText(state.message, 1024))) return undefined;
  const progress = terminalRecord(state.progress, ["phase", "current", "total", "currentFile", "currentRepository"]);
  if (!progress || progress.phase !== status || !terminalCount(progress.current) || !terminalCount(progress.total)
    || (status === "completed" && progress.current !== progress.total)
    || (progress.currentFile !== undefined && !terminalText(progress.currentFile, 16 * 1024))
    || (progress.currentRepository !== undefined && !terminalText(progress.currentRepository, 16 * 1024))) return undefined;
  state.progress = progress;
  const canonical = stableJsonStringify(state);
  return Buffer.byteLength(canonical) <= MAX_TERMINAL_STATE_BYTES ? { state, canonical } : undefined;
};

const validateIndexJobTerminalReceipt = (value: unknown, projectId: string, jobId: string): IndexJobTerminalReceipt | undefined => {
  const receipt = terminalRecord(value, ["projectId", "jobId", "status", "fence", "createdOrder", "published", "requestDigest", "state"]);
  if (!receipt || receipt.projectId !== projectId || receipt.jobId !== jobId
    || (receipt.status !== "completed" && receipt.status !== "failed")
    || !terminalCounter(receipt.fence) || !terminalCounter(receipt.createdOrder)
    || typeof receipt.published !== "boolean" || (receipt.status === "failed" && receipt.published)
    || typeof receipt.requestDigest !== "string" || !/^[0-9a-f]{64}$/.test(receipt.requestDigest)) return undefined;
  const snapshot = terminalSnapshot(receipt.state, projectId, jobId, receipt.status);
  if (!snapshot) return undefined;
  return { projectId, jobId, status: receipt.status, fence: receipt.fence, createdOrder: receipt.createdOrder,
    published: receipt.published, requestDigest: receipt.requestDigest, state: snapshot.state };
};

const prepareIndexJobTerminal = (input: IndexJobTerminalRequest) => {
  const record = terminalRecord(input, ["projectId", "jobId", "workerId", "claimId", "fence", "status", "state", "catalog"]);
  if (!record) return undefined;
  const { projectId, jobId, workerId, claimId, fence, status } = record;
  if (typeof projectId !== "string" || typeof jobId !== "string" || !validTerminalPath(projectId, jobId)
    || typeof workerId !== "string" || !/^[A-Za-z0-9_.-]{1,128}$/.test(workerId)
    || typeof claimId !== "string" || !/^[A-Za-z0-9_.-]{1,128}$/.test(claimId)
    || !terminalCounter(fence) || (status !== "completed" && status !== "failed")) return undefined;
  const snapshot = terminalSnapshot(record.state, projectId, jobId, status);
  if (!snapshot) return undefined;
  let catalog: { summary: string; full: string } | undefined;
  if (status === "completed") {
    const raw = terminalRecord(record.catalog, ["summary", "full"]);
    if (!raw || !terminalText(raw.summary, MAX_TERMINAL_CATALOG_BYTES) || !terminalText(raw.full, MAX_TERMINAL_CATALOG_BYTES)) return undefined;
    catalog = { summary: raw.summary, full: raw.full };
  } else if (record.catalog !== undefined) {
    return undefined;
  }
  const body = stableJsonStringify({ workerId, claimId, fence, status, state: snapshot.state, ...(catalog ? { catalog } : {}) });
  if (Buffer.byteLength(body) > MAX_TERMINAL_BODY_BYTES) return undefined;
  const hash = createHash("sha256").update("veriqorn/index-job-terminal/v2\0");
  const fieldLength = Buffer.alloc(8);
  const fenceBytes = Buffer.alloc(8);
  fenceBytes.writeBigInt64BE(BigInt(fence));
  const fields = [projectId, jobId, workerId, claimId, fenceBytes, status, snapshot.canonical];
  if (catalog) fields.push(catalog.summary, catalog.full);
  for (const field of fields) {
    fieldLength.writeBigUInt64BE(BigInt(typeof field === "string" ? Buffer.byteLength(field) : field.length));
    hash.update(fieldLength).update(field);
  }
  return { projectId, jobId, fence, status, snapshot: snapshot.canonical, body, digest: hash.digest("hex") };
};

const parseAuthUser = (value: unknown): AuthUser | undefined => {
  if (!isRecord(value) || typeof value.sub !== "string" || !/^[1-9]\d*$/.test(value.sub)
    || typeof value.email !== "string" || typeof value.name !== "string"
    || (value.role !== "admin" && value.role !== "user" && value.role !== "kb_viewer")) return undefined;
  return { sub: value.sub, email: value.email, name: value.name, role: value.role };
};

export type RustApiKeyUser = { id: number; expiresAt: Date | null; user: AuthUser };

const parseProjectMember = (member: unknown, projectId: string): ProjectMemberResult | undefined => {
  if (!isRecord(member) || member.projectId !== projectId || typeof member.userId !== "number" || !Number.isInteger(member.userId)
    || typeof member.userName !== "string" || typeof member.userEmail !== "string" || typeof member.projectName !== "string"
    || (member.projectRole !== "owner" && member.projectRole !== "maintainer" && member.projectRole !== "viewer")
    || typeof member.createdAt !== "string" || typeof member.updatedAt !== "string") return undefined;
  return { userId: member.userId, userName: member.userName, userEmail: member.userEmail, projectId,
    projectName: member.projectName, projectRole: member.projectRole,
    createdAt: new Date(member.createdAt).toISOString(), updatedAt: new Date(member.updatedAt).toISOString() };
};

const parseApiKeyView = (value: unknown): ApiKeyView | undefined => {
  if (!isRecord(value)) return undefined;
  const key = { ...value };
  for (const field of ["createdAt", "lastUsedAt", "expiresAt"]) {
    if (typeof key[field] !== "string") continue;
    const date = new Date(key[field]);
    if (!Number.isFinite(date.getTime())) return undefined;
    key[field] = date.toISOString();
  }
  const parsed = apiKeySchema.safeParse(key);
  return parsed.success ? parsed.data : undefined;
};

export type RustChatConversation = Record<string, unknown> & {
  id: number;
  title: string;
  userId: number;
  projectId: number | null;
  createdAt: string;
  updatedAt: string;
};

export type RustChatMessage = Record<string, unknown> & {
  id: number;
  conversationId: number;
  role: string;
  content: string;
  codeReferences: unknown[] | null;
  tokenUsage: Record<string, unknown> | null;
  model: string | null;
  createdAt: string;
};

export type RustKnowledgeBaseArticle = Record<string, unknown> & {
  id: number;
  projectId: string;
  slug: string;
  title: string;
  content: string;
  category: string;
  order: number;
  generatedAt: string;
  indexVersion: string | null;
  metadata: Record<string, unknown>;
  createdAt: string;
  updatedAt: string;
};

export type RustKnowledgeBaseStatusSnapshot = {
  articleCount: number;
  lastGeneratedAt: string | null;
  indexVersion: string | null;
};

export type RustTestCoverageInventory = {
  projectId: string;
  value: string | null;
};

export type RustCoverageInventoryRebuildInput = {
  projectId: string;
  includeImportedRunResults: boolean;
  indexedTestFiles: number;
  indexedTestUnitIds: string[];
  generatedAt: string;
  units: Array<{
    unitId: string;
    unitType: "api_endpoint" | "domain_operation" | "ui_flow";
    moduleKey: string;
    displayName: string;
    isCritical: boolean;
    testKeywords: string[];
  }>;
};

export type RustCoverageInventory = {
  projectId: string;
  indexedTestFiles: number;
  totalUnits: number;
  units: Array<{
    unitId: string;
    unitType: "api_endpoint" | "domain_operation" | "ui_flow";
    moduleKey: string;
    displayName: string;
    isCritical: boolean;
    evidence: {
      codePresence: number;
      indexedTestPresence: number;
      testPresence: number;
      executionFreshness: number;
      executionStability: number;
      assertionDepth: number;
      incidentLink: number;
    };
  }>;
  generatedAt: string;
};

export type RustCoverageSummaryAggregate = {
  weightedCoverageSum: number;
  riskWeightSum: number;
  confidenceWeightedSum: number;
  totalUnits: number;
  coveredUnits: number;
};

export type RustCoverageBreakdownItem = {
  unitId: string;
  displayName: string;
  moduleKey: string;
  effectiveCoverage: number;
  riskWeight: number;
  unitConfidence: number;
  evidence: {
    codePresence: number;
    indexedTestPresence: number;
    testPresence: number;
    executionFreshness: number;
    executionStability: number;
    assertionDepth: number;
    incidentLink: number;
  };
};

export type RustCoverageModuleAggregate = {
  moduleKey: string;
  coverageSum: number;
  weightSum: number;
  total: number;
  covered: number;
  confidenceSum: number;
};

export type RustCoverageGapItem = {
  unitId: string;
  displayName: string;
  moduleKey: string;
  effectiveCoverage: number;
  riskWeight: number;
  priority: "critical" | "high" | "medium" | "low";
  reason: string;
};

const normalizeChatDate = (row: Record<string, unknown>, field: string): boolean => {
  const value = row[field];
  if (typeof value !== "string") return false;
  const date = new Date(value);
  if (!Number.isFinite(date.getTime())) return false;
  row[field] = date.toISOString();
  return true;
};

const parseRustChatMessage = (value: unknown): RustChatMessage | undefined => {
  if (!isRecord(value) || !Number.isInteger(value.id) || !Number.isInteger(value.conversationId)
    || typeof value.role !== "string" || typeof value.content !== "string"
    || (value.codeReferences !== null && !Array.isArray(value.codeReferences))
    || (value.tokenUsage !== null && !isRecord(value.tokenUsage))
    || (value.model !== null && typeof value.model !== "string")) return undefined;
  const row = { ...value };
  if (!normalizeChatDate(row, "createdAt")) return undefined;
  if (row.codeReferences === undefined) row.codeReferences = null;
  if (row.tokenUsage === undefined) row.tokenUsage = null;
  if (row.model === undefined) row.model = null;
  return row as RustChatMessage;
};

const parseRustChatConversation = (value: unknown): RustChatConversation | undefined => {
  if (!isRecord(value) || !Number.isInteger(value.id) || typeof value.title !== "string"
    || !Number.isInteger(value.userId) || (value.projectId !== null && !Number.isInteger(value.projectId))) return undefined;
  const row = { ...value };
  if (!normalizeChatDate(row, "createdAt") || !normalizeChatDate(row, "updatedAt")) return undefined;
  if (row.projectId === undefined) row.projectId = null;
  if (row.messages !== undefined) {
    if (!Array.isArray(row.messages)) return undefined;
    const messages = row.messages.map(parseRustChatMessage);
    if (messages.some((message) => !message)) return undefined;
    row.messages = messages;
  }
  return row as RustChatConversation;
};

const parseRustKnowledgeBaseArticle = (value: unknown): RustKnowledgeBaseArticle | undefined => {
  if (!isRecord(value) || !Number.isInteger(value.id) || typeof value.projectId !== "string"
    || typeof value.slug !== "string" || typeof value.title !== "string" || typeof value.content !== "string"
    || typeof value.category !== "string" || !Number.isInteger(value.order)
    || (value.indexVersion !== null && typeof value.indexVersion !== "string") || !isRecord(value.metadata)) return undefined;
  const row = { ...value };
  for (const field of ["generatedAt", "createdAt", "updatedAt"]) {
    if (!normalizeChatDate(row, field)) return undefined;
  }
  return row as RustKnowledgeBaseArticle;
};

const parseRerunJob = (row: unknown, projectId: string, jobId: string): TestRerunJobResponse | undefined => {
  if (!isRecord(row) || row.projectId !== projectId || row.jobId !== jobId || !Number.isInteger(row.parentRunId)) return undefined;
  if (typeof row.status !== "string" || !["queued", "running", "completed", "failed", "canceled"].includes(row.status)) return undefined;
  if (typeof row.framework !== "string" || !["junit", "playwright", "testng"].includes(row.framework)) return undefined;
  if (typeof row.executionMode !== "string" || !["agent", "ci-webhook"].includes(row.executionMode)) return undefined;
  if (typeof row.selectionMode !== "string" || !["failed_or_broken", "selected", "single"].includes(row.selectionMode)) return undefined;
  if (row.childRunId !== null && !Number.isInteger(row.childRunId)) return undefined;
  if (row.message !== null && typeof row.message !== "string") return undefined;
  const result: Record<string, unknown> = {
    jobId, projectId, parentRunId: row.parentRunId, status: row.status,
    framework: row.framework, executionMode: row.executionMode, selectionMode: row.selectionMode,
    selectors: Array.isArray(row.selectors) ? row.selectors : [],
  };
  if (row.childRunId !== null) result.childRunId = row.childRunId;
  if (row.message) result.message = row.message;
  for (const key of ["createdAt", "updatedAt", "startedAt", "completedAt"]) {
    if (row[key] === null && ["startedAt", "completedAt"].includes(key)) continue;
    if (typeof row[key] !== "string") return undefined;
    const date = new Date(row[key]);
    if (!Number.isFinite(date.getTime())) return undefined;
    result[key] = date.toISOString();
  }
  return result as unknown as TestRerunJobResponse;
};

const normalizeDateFields = (
  value: unknown,
): Record<string, unknown> | undefined => {
  if (!isRecord(value)) return undefined;
  const normalized = { ...value };
  for (const field of ["startTime", "endTime"] as const) {
    const dateValue = normalized[field];
    if (dateValue === null || dateValue === undefined) continue;
    if (typeof dateValue !== "string") return undefined;
    const date = new Date(dateValue);
    if (!Number.isFinite(date.getTime())) return undefined;
    normalized[field] = date.toISOString();
  }
  return normalized;
};

const normalizeRows = (value: unknown): Array<Record<string, unknown>> | undefined => {
  if (!Array.isArray(value)) return undefined;
  const rows: Array<Record<string, unknown>> = [];
  for (const row of value) {
    const normalized = normalizeDateFields(row);
    if (!normalized) return undefined;
    rows.push(normalized);
  }
  return rows;
};

export class RustRunsReaderClient {
  constructor(
    private readonly baseUrl: string,
    private readonly token: string,
    private readonly fetchImpl: FetchLike = fetch,
  ) {}

  async verifySessionJwt(token: string, policyProof: string): Promise<AuthUser | null | undefined> {
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/auth/verify-session", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify({ token, policyProof }), redirect: "error", signal: AbortSignal.timeout(3000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt)) return undefined;
      return receipt.user === null ? null : parseAuthUser(receipt.user);
    } catch {
      return undefined;
    }
  }

  async issueSessionJwt(claims: string, proof: string): Promise<string | null | undefined> {
    if (Buffer.byteLength(claims) > 4096) return undefined;
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/auth/issue-session", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify({ claims, proof }), redirect: "error", signal: AbortSignal.timeout(1000),
      });
      const receipt: unknown = await response.json();
      if (!isRecord(receipt)) return undefined;
      if (!response.ok) {
        if (response.status === 409 && isRecord(receipt.error) && receipt.error.code === "JWT_SESSION_CHANGED") return null;
        return undefined;
      }
      if (typeof receipt.token !== "string") return undefined;
      const signed = [Buffer.from('{"alg":"HS256"}').toString("base64url"), Buffer.from(claims).toString("base64url")].join(".");
      const token = receipt.token.split(".");
      return token.length === 3 && token.slice(0, 2).join(".") === signed && /^[A-Za-z0-9_-]{43}$/.test(token[2]!)
        ? receipt.token : undefined;
    } catch {
      return undefined;
    }
  }

  async getSessionUser(userId: number, version: number): Promise<AuthUser | null | undefined> {
    if (!Number.isInteger(userId) || userId <= 0 || userId > 2147483647
      || !Number.isInteger(version) || version < -2147483648 || version > 2147483647) return undefined;
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/auth/session-user", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify({ userId, version }), redirect: "error", signal: AbortSignal.timeout(3000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.userId !== userId) return undefined;
      if (receipt.user === null) return null;
      const user = parseAuthUser(receipt.user);
      return user?.sub === String(userId) ? user : undefined;
    } catch {
      return undefined;
    }
  }

  async getApiKeyUser(keyHash: string): Promise<RustApiKeyUser | null | undefined> {
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/auth/api-key-user", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify({ keyHash }), redirect: "error", signal: AbortSignal.timeout(3000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt)) return undefined;
      if (receipt.key === null) return null;
      const key = receipt.key;
      if (!isRecord(key) || typeof key.id !== "number" || !Number.isSafeInteger(key.id) || key.id <= 0
        || (key.expiresAt !== null && typeof key.expiresAt !== "string")) return undefined;
      const user = parseAuthUser(key.user);
      const expiresAt = key.expiresAt === null ? null : new Date(key.expiresAt);
      if (!user || (expiresAt && !Number.isFinite(expiresAt.getTime()))) return undefined;
      return { id: key.id, expiresAt, user };
    } catch {
      return undefined;
    }
  }

  async listProjectMembers(projectId: string): Promise<ProjectMemberResult[] | undefined> {
    try {
      const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/memberships`, this.baseUrl);
      const response = await this.fetchImpl(url, {
        headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(3000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || !Array.isArray(receipt.members)) return undefined;
      const members: ProjectMemberResult[] = [];
      for (const row of receipt.members as unknown[]) {
        const member = parseProjectMember(row, projectId);
        if (!member) return undefined;
        members.push(member);
      }
      return members;
    } catch {
      return undefined;
    }
  }

  async listProjects(userId: number, includeArchived: boolean): Promise<ProjectView[] | undefined> {
    if (!Number.isInteger(userId) || userId <= 0 || userId > 2147483647) return undefined;
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/projects/list", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify({ userId, includeArchived }), redirect: "error", signal: AbortSignal.timeout(3000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.userId !== userId || receipt.includeArchived !== includeArchived || !Array.isArray(receipt.projects)) return undefined;
      const projects: ProjectView[] = [];
      for (const row of receipt.projects as unknown[]) {
        const project = projectSchema.safeParse(row);
        if (!project.success || (!includeArchived && project.data.isArchived)) return undefined;
        projects.push({ ...project.data, createdAt: new Date(project.data.createdAt).toISOString(), updatedAt: new Date(project.data.updatedAt).toISOString() });
      }
      return projects;
    } catch {
      return undefined;
    }
  }

  async listUserProjectAccess(actorId: number, userId?: number): Promise<z.infer<typeof userAccessReportSchema>["users"] | undefined> {
    if (!Number.isInteger(actorId) || actorId <= 0 || actorId > 2147483647 || (userId !== undefined && userId > 2147483647)) return undefined;
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/projects/user-access", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify({ actorId, userId }), redirect: "error", signal: AbortSignal.timeout(3000),
      });
      const receipt: unknown = await response.json();
      if (!response.ok) {
        const error = isRecord(receipt) ? receipt.error : undefined;
        if (response.status === 403 && isRecord(error) && error.code === "ADMIN_REQUIRED") {
          throw new HttpError(403, "ADMIN_REQUIRED", "Administrator access required");
        }
        return undefined;
      }
      const parsed = userAccessReportSchema.safeParse(receipt);
      if (!parsed.success || parsed.data.actorId !== actorId || parsed.data.userId !== (userId ?? null)) return undefined;
      if (userId !== undefined && parsed.data.users.some((user) => user.userId !== userId)) return undefined;
      return parsed.data.users;
    } catch (error) {
      if (error instanceof HttpError) throw error;
      return undefined;
    }
  }

  async createProject(actorId: number, project: ProjectInsert, isDefault = false): Promise<void> {
    const response = await this.fetchImpl(new URL("/internal/v1/projects/create", this.baseUrl), {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ actorId, ...project, isDefault }), redirect: "error", signal: AbortSignal.timeout(5000),
    });
    const receipt: unknown = await response.json();
    if (!response.ok) {
      if (response.status === 403 && isRecord(receipt) && isRecord(receipt.error) && receipt.error.code === "ADMIN_REQUIRED") {
        throw new HttpError(403, "ADMIN_REQUIRED", "Administrator access required");
      }
      throw new Error("Rust project creation failed after dispatch");
    }
    if (!isRecord(receipt) || receipt.id !== project.id) throw new Error("Invalid Rust project creation response after dispatch");
  }

  async updateProjectDetails(actorId: number, projectId: string, details: ProjectDetails): Promise<void> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/details`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ actorId, ...details, updateDescription: details.description !== undefined }),
      redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (response.status === 204) return;
    if (response.status === 403) {
      const receipt: unknown = await response.json();
      if (isRecord(receipt) && isRecord(receipt.error) && receipt.error.code === "PROJECT_FORBIDDEN") {
        throw new HttpError(403, "PROJECT_FORBIDDEN", "Project access denied");
      }
    }
    throw new Error("Rust project update failed after dispatch");
  }

  async setProjectDefault(actorId: number, projectId: string, isDefault: boolean): Promise<void> {
    if (!Number.isInteger(actorId) || actorId <= 0 || actorId > 2147483647 || !projectId.trim()) {
      throw new Error("Invalid Rust project default request");
    }
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/default`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ actorId, isDefault }), redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (response.status === 204) return;
    if (response.status === 403) {
      const receipt: unknown = await response.json();
      if (isRecord(receipt) && isRecord(receipt.error) && receipt.error.code === "PROJECT_FORBIDDEN") {
        throw new HttpError(403, "PROJECT_FORBIDDEN", "Project access denied");
      }
    }
    if (response.status === 404) {
      const receipt: unknown = await response.json().catch(() => undefined);
      if (isRecord(receipt) && isRecord(receipt.error) && receipt.error.code === "PROJECT_NOT_FOUND") {
        throw new HttpError(404, "PROJECT_NOT_FOUND", "Project not found");
      }
    }
    throw new Error("Rust project default update failed after dispatch");
  }

  async archiveProject(actorId: number, projectId: string): Promise<ProjectView> {
    if (!Number.isInteger(actorId) || actorId <= 0 || actorId > 2147483647 || !projectId.trim()) {
      throw new Error("Invalid Rust project archive request");
    }
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/archive`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ actorId }), redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (response.status !== 200) {
      const receipt: unknown = await response.json().catch(() => undefined);
      const code = isRecord(receipt) && isRecord(receipt.error) && typeof receipt.error.code === "string"
        ? receipt.error.code
        : undefined;
      if (code === "PROJECT_FORBIDDEN") throw new HttpError(403, code, "Project access denied");
      if (code === "PROJECT_NOT_FOUND") throw new HttpError(404, code, "Project not found");
      if (code === "PROJECT_ARCHIVED") throw new HttpError(400, code, "Project is archived");
      if (code === "PROJECT_VALIDATION") throw new HttpError(400, code, "Default project cannot be archived");
      throw new Error("Rust project archive failed after dispatch");
    }
    const parsed = projectSchema.safeParse(await response.json());
    if (!parsed.success || parsed.data.id !== projectId || !parsed.data.isArchived || parsed.data.isDefault) {
      throw new Error("Invalid Rust project archive response after dispatch");
    }
    return {
      ...parsed.data,
      createdAt: new Date(parsed.data.createdAt).toISOString(),
      updatedAt: new Date(parsed.data.updatedAt).toISOString(),
    };
  }

  async deleteProjectPermanently(actorId: number, projectId: string): Promise<ProjectView> {
    if (!Number.isInteger(actorId) || actorId <= 0 || actorId > 2147483647 || !projectId.trim()) {
      throw new Error("Invalid Rust project permanent delete request");
    }
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/permanent-delete`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ actorId }), redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (response.status !== 200) {
      const receipt: unknown = await response.json().catch(() => undefined);
      const code = isRecord(receipt) && isRecord(receipt.error) && typeof receipt.error.code === "string"
        ? receipt.error.code
        : undefined;
      if (code === "PROJECT_FORBIDDEN") throw new HttpError(403, code, "Project access denied");
      if (code === "PROJECT_NOT_FOUND") throw new HttpError(404, code, "Project not found");
      if (code === "PROJECT_VALIDATION") throw new HttpError(400, code, "Default project cannot be deleted");
      throw new Error("Rust project permanent delete failed after dispatch");
    }
    const parsed = projectSchema.safeParse(await response.json());
    if (!parsed.success || parsed.data.id !== projectId || parsed.data.isDefault) {
      throw new Error("Invalid Rust project permanent delete response after dispatch");
    }
    return {
      ...parsed.data,
      createdAt: new Date(parsed.data.createdAt).toISOString(),
      updatedAt: new Date(parsed.data.updatedAt).toISOString(),
    };
  }

  private async chatAction(action: string, payload: Record<string, unknown>): Promise<unknown> {
    let response: Response;
    try {
      response = await this.fetchImpl(new URL(`/internal/v1/chat/${action}`, this.baseUrl), {
        method: "POST",
        headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify(payload), redirect: "error", signal: AbortSignal.timeout(5000),
      });
    } catch (error) {
      throw new Error("Rust chat request failed after dispatch", { cause: error });
    }
    const receipt: unknown = await response.json().catch(() => undefined);
    if (!response.ok) {
      if (isRecord(receipt) && isRecord(receipt.error)) {
        const code = typeof receipt.error.code === "string" ? receipt.error.code : "CHAT_STORAGE_FAILED";
        const message = typeof receipt.error.message === "string" ? receipt.error.message : "Chat storage failed";
        throw new HttpError(response.status, code, message);
      }
      throw new Error("Rust chat request failed after dispatch");
    }
    if (!isRecord(receipt) || !Object.prototype.hasOwnProperty.call(receipt, "result")) {
      throw new Error("Invalid Rust chat response after dispatch");
    }
    return receipt.result;
  }

  private chatUserId(userId: number): void {
    if (!Number.isInteger(userId) || userId <= 0 || userId > 2147483647) {
      throw new Error("Invalid Rust chat user");
    }
  }

  async listChatConversations(userId: number): Promise<RustChatConversation[]> {
    this.chatUserId(userId);
    const result = await this.chatAction("list", { userId });
    if (!Array.isArray(result)) throw new Error("Invalid Rust chat conversation list after dispatch");
    const rows = result.map(parseRustChatConversation);
    if (rows.some((row) => !row)) throw new Error("Invalid Rust chat conversation list after dispatch");
    return rows as RustChatConversation[];
  }

  async createChatConversation(userId: number, projectId?: number): Promise<RustChatConversation> {
    this.chatUserId(userId);
    const result = await this.chatAction("create", { userId, ...(projectId === undefined ? {} : { projectId }) });
    const row = parseRustChatConversation(result);
    if (!row || row.userId !== userId || row.title !== "New Chat") {
      throw new Error("Invalid Rust chat create response after dispatch");
    }
    return row;
  }

  async getChatConversation(userId: number, id: number): Promise<RustChatConversation> {
    this.chatUserId(userId);
    if (!Number.isInteger(id) || id <= 0 || id > 2147483647) throw new Error("Invalid Rust chat conversation id");
    const row = parseRustChatConversation(await this.chatAction("get", { userId, id }));
    if (!row || row.id !== id || row.userId !== userId) throw new Error("Invalid Rust chat get response after dispatch");
    return row;
  }

  async deleteChatConversation(userId: number, id: number): Promise<void> {
    this.chatUserId(userId);
    if (!Number.isInteger(id) || id <= 0 || id > 2147483647) throw new Error("Invalid Rust chat conversation id");
    const result = await this.chatAction("delete", { userId, id });
    if (!isRecord(result) || result.id !== id) throw new Error("Invalid Rust chat delete response after dispatch");
  }

  async updateChatConversationTitle(userId: number, id: number, title: string): Promise<RustChatConversation> {
    this.chatUserId(userId);
    if (!Number.isInteger(id) || id <= 0 || id > 2147483647 || typeof title !== "string") throw new Error("Invalid Rust chat title request");
    const row = parseRustChatConversation(await this.chatAction("title", { userId, id, title }));
    if (!row || row.id !== id || row.userId !== userId || row.title !== title) throw new Error("Invalid Rust chat title response after dispatch");
    return row;
  }

  async listChatMessages(userId: number, conversationId: number): Promise<RustChatMessage[]> {
    this.chatUserId(userId);
    if (!Number.isInteger(conversationId) || conversationId <= 0 || conversationId > 2147483647) throw new Error("Invalid Rust chat conversation id");
    const result = await this.chatAction("messages", { userId, id: conversationId });
    if (!Array.isArray(result)) throw new Error("Invalid Rust chat message list after dispatch");
    const messages = result.map(parseRustChatMessage);
    if (messages.some((message) => !message || message.conversationId !== conversationId)) throw new Error("Invalid Rust chat message list after dispatch");
    return messages as RustChatMessage[];
  }

  async addChatMessage(userId: number, conversationId: number, role: string, content: string): Promise<RustChatMessage> {
    this.chatUserId(userId);
    if (!Number.isInteger(conversationId) || conversationId <= 0 || conversationId > 2147483647 || typeof role !== "string" || typeof content !== "string") {
      throw new Error("Invalid Rust chat message request");
    }
    const message = parseRustChatMessage(await this.chatAction("add-message", { userId, id: conversationId, role, content }));
    if (!message || message.conversationId !== conversationId || message.role !== role || message.content !== content) {
      throw new Error("Invalid Rust chat message response after dispatch");
    }
    return message;
  }

  async deleteChatMessage(userId: number, messageId: number): Promise<void> {
    this.chatUserId(userId);
    if (!Number.isInteger(messageId) || messageId <= 0 || messageId > 2147483647) throw new Error("Invalid Rust chat message id");
    const result = await this.chatAction("delete-message", { userId, id: messageId });
    if (!isRecord(result) || result.exists !== true || result.deleted !== true) throw new Error("Invalid Rust chat message delete response after dispatch");
  }

  async scoreRetrieval(input: { projectId: string; topK: number; terms: Array<{ token: string; idfBits: string }>; chunks: Array<{ tokens: string[]; boost: number }> }): Promise<Array<{ index: number; relevance: number }> | undefined> {
    try {
      if (!input.projectId || input.projectId.length > 64 || !Number.isInteger(input.topK) || input.topK < 1 || input.topK > 50 || !input.terms.length || input.terms.length > 4096 || input.chunks.length > 100_000 || input.terms.length * input.chunks.length > 1_000_000) return undefined;
      const decode = (hex: string): number => {
        if (!/^[0-9a-f]{16}$/.test(hex)) return NaN;
        const data = new DataView(new ArrayBuffer(8));
        data.setBigUint64(0, BigInt("0x" + hex), false);
        return data.getFloat64(0, false);
      };
      const encode = (value: number): string => {
        const data = new DataView(new ArrayBuffer(8));
        data.setFloat64(0, value, false);
        return data.getBigUint64(0, false).toString(16).padStart(16, "0");
      };
      const terms = input.terms.map((term) => ({ token: term.token, idf: decode(term.idfBits) }));
      if (terms.some((term) => !Number.isFinite(term.idf) || term.idf < 0) || input.chunks.some((chunk) => !Number.isSafeInteger(chunk.boost) || chunk.boost < 0 || chunk.boost > 4294967295)) return undefined;
      const body = JSON.stringify(input);
      if (Buffer.byteLength(body) > 1024 * 1024) return undefined;
      const response = await this.fetchImpl(new URL(`/internal/v1/projects/${encodeURIComponent(input.projectId)}/ai/retrieval-score`, this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" }, body, redirect: "error", signal: AbortSignal.timeout(1000),
      });
      if (!response.ok) return undefined;
      const result: unknown = await response.json();
      if (!isRecord(result) || result.projectId !== input.projectId || !Array.isArray(result.rows)) return undefined;
      const rows = result.rows;
      const scored = input.chunks.flatMap((chunk, index) => {
        const counts = new Map<string, number>();
        for (const token of chunk.tokens) counts.set(token, (counts.get(token) ?? 0) + 1);
        let score = 0;
        for (const term of terms) { const tf = counts.get(term.token) ?? 0; if (tf) score += (tf / (tf + 1.2)) * term.idf; }
        score += chunk.boost;
        return score > 0 ? [{ index, score }] : [];
      }).sort((a, b) => b.score - a.score).slice(0, input.topK);
      const maxScore = scored[0]?.score ?? 1;
      const expected = scored.map(({ index, score }) => ({ index, scoreBits: encode(score), relevanceBits: encode(Math.min(1, maxScore > 0 ? score / maxScore : 0)) }));
      if (rows.length !== expected.length || expected.some((item, i) => {
        const row: unknown = rows[i];
        return !isRecord(row) || row.index !== item.index || row.scoreBits !== item.scoreBits || row.relevanceBits !== item.relevanceBits;
      })) return undefined;
      return rows.map((row) => ({ index: row.index as number, relevance: decode(row.relevanceBits as string) }));
    } catch { return undefined; }
  }

  async tokenizeIndexChunks(pieces: readonly string[]): Promise<string[][] | undefined> {
    if (pieces.length > 160) return undefined;
    const body = JSON.stringify(pieces);
    if (Buffer.byteLength(body) > 256 * 1024) return undefined;
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/ai/index-tokens", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body, redirect: "error", signal: AbortSignal.timeout(1000),
      });
      if (!response.ok) return undefined;
      const tokens: unknown = await response.json();
      if (!Array.isArray(tokens) || tokens.length !== pieces.length || !tokens.every((row) =>
        Array.isArray(row) && row.every((token) => typeof token === "string" && token.length >= 2))) return undefined;
      return tokens;
    } catch {
      return undefined;
    }
  }

  async splitIndexContent(content: string): Promise<string[] | undefined> {
    const body = JSON.stringify({ content });
    if (Buffer.byteLength(body) > 256 * 1024) return undefined;
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/ai/index-chunks", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body, redirect: "error", signal: AbortSignal.timeout(1000),
      });
      if (!response.ok) return undefined;
      const result: unknown = await response.json();
      if (!Array.isArray(result) || result.length === 0 || !result.every((chunk) => typeof chunk === "string")) {
        return undefined;
      }
      const chunks = result as string[];
      const chunkSize = 1600;
      const overlap = 160;
      const expectedCount = content.length <= chunkSize
        ? 1
        : Math.ceil((content.length - chunkSize) / (chunkSize - overlap)) + 1;
      if (chunks.length !== expectedCount) return undefined;
      if (content.length <= chunkSize) return chunks[0] === content ? chunks : undefined;

      const splitsSurrogatePair = (index: number) => {
        if (index <= 0 || index >= content.length) return false;
        const before = content.charCodeAt(index - 1);
        const after = content.charCodeAt(index);
        return before >= 0xd800 && before <= 0xdbff && after >= 0xdc00 && after <= 0xdfff;
      };
      let start = 0;
      for (let index = 0; index < chunks.length; index += 1) {
        const end = Math.min(content.length, start + chunkSize);
        const chunk = chunks[index]!;
        if (end <= start || splitsSurrogatePair(start) || splitsSurrogatePair(end)
          || chunk.length !== end - start || !content.startsWith(chunk, start)) {
          return undefined;
        }
        if (index > 0 && chunk.slice(0, overlap) !== chunks[index - 1]!.slice(-overlap)) return undefined;
        if (end === content.length) return index === chunks.length - 1 ? chunks : undefined;
        start = end - overlap;
      }
      return undefined;
    } catch {
      return undefined;
    }
  }

  async assignProjectMember(projectId: string, actorId: number, userId: number, projectRole: ProjectRole): Promise<ProjectMemberResult> {
    const receipt = await this.writeProjectMembership(projectId, "memberships", actorId, userId, projectRole);
    if (receipt.outcome === "user_not_found") throw new HttpError(404, "USER_NOT_FOUND", "User not found");
    const member = parseProjectMember(receipt.member, projectId);
    if (receipt.outcome !== "saved" || !member || member.userId !== userId || member.projectRole !== projectRole) {
      throw new Error("Invalid Rust project member response after dispatch");
    }
    return member;
  }

  async removeProjectMember(projectId: string, actorId: number, userId: number): Promise<{ success: boolean; userId: number; projectId: string }> {
    const receipt = await this.writeProjectMembership(projectId, "membership-revocations", actorId, userId);
    if (receipt.outcome === "member_not_found") throw new HttpError(404, "MEMBER_NOT_FOUND", "Project member not found");
    if (receipt.outcome !== "removed") throw new Error("Invalid Rust project member response after dispatch");
    return { success: true, userId, projectId };
  }

  private async writeProjectMembership(projectId: string, action: "memberships" | "membership-revocations", actorId: number, userId: number, projectRole?: ProjectRole): Promise<Record<string, unknown>> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/${action}`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ actorId, userId, projectRole }), redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust project member write failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.projectId !== projectId || receipt.userId !== userId) {
      throw new Error("Invalid Rust project member response after dispatch");
    }
    if (receipt.outcome === "forbidden") throw new HttpError(403, "PROJECT_FORBIDDEN", "Project access denied");
    return receipt;
  }

  async checkProjectAccess(projectId: string, userId: number, roles: ProjectRole[]): Promise<boolean | undefined> {
    if (!Number.isInteger(userId) || userId <= 0 || userId > 2147483647) return undefined;
    try {
      const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/access`, this.baseUrl);
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify({ userId, roles }), redirect: "error", signal: AbortSignal.timeout(3000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || receipt.userId !== userId
        || typeof receipt.allowed !== "boolean") return undefined;
      return receipt.allowed;
    } catch {
      return undefined;
    }
  }

  async getProjectSubscriptions(userId: number, projectIds: string[]): Promise<string[] | undefined> {
    if (!Number.isInteger(userId) || userId <= 0 || userId > 2147483647) return undefined;
    const body = JSON.stringify({ userId, projectIds });
    if (Buffer.byteLength(body) > 2 * 1024 * 1024) return undefined;
    const candidates = new Set(projectIds);
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/auth/project-subscriptions", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body, redirect: "error", signal: AbortSignal.timeout(3000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.userId !== userId || !Array.isArray(receipt.projectIds)
        || !receipt.projectIds.every((id) => typeof id === "string" && candidates.has(id))) return undefined;
      return receipt.projectIds;
    } catch {
      return undefined;
    }
  }

  async revokeAccountSessions(userId: number): Promise<void> {
    const url = new URL(`/internal/v1/auth/users/${userId}/revoke-sessions`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust session revocation failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.userId !== userId || receipt.completed !== true) {
      throw new Error("Invalid Rust session revocation response after dispatch");
    }
  }

  async updateAccountPasswordHash(userId: number, expectedSessionVersion: number, passwordHash: string): Promise<boolean> {
    const url = new URL(`/internal/v1/auth/users/${userId}/password-hash`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ expectedSessionVersion, passwordHash }), redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust password write failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.userId !== userId || typeof receipt.updated !== "boolean") {
      throw new Error("Invalid Rust password write response after dispatch");
    }
    return receipt.updated;
  }

  async updateAccountName(userId: number, name: string): Promise<AuthUser | null> {
    const url = new URL(`/internal/v1/auth/users/${userId}/profile`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ name }), redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust profile write failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.userId !== userId) throw new Error("Invalid Rust profile response after dispatch");
    if (receipt.user === null) return null;
    const user = parseAuthUser(receipt.user);
    if (user?.sub !== String(userId)) throw new Error("Invalid Rust profile user after dispatch");
    return user;
  }

  async createProfileApiKey(fields: Pick<ApiKeyRow, "userId" | "keyHash" | "keyPrefix" | "name" | "expiresAt">): Promise<ApiKeyView> {
    const { userId, ...metadata } = fields;
    const url = new URL(`/internal/v1/auth/users/${userId}/api-keys`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ ...metadata, timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone }),
      redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust API key creation failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.userId !== userId || !isRecord(receipt.key) || receipt.key.keyPrefix !== metadata.keyPrefix) {
      throw new Error("Invalid Rust API key creation response after dispatch");
    }
    const key = parseApiKeyView(receipt.key);
    if (!key) throw new Error("Invalid Rust API key data after dispatch");
    return key;
  }

  async listProfileApiKeys(userId: number): Promise<ApiKeyView[] | undefined> {
    try {
      const url = new URL(`/internal/v1/auth/users/${userId}/api-keys`, this.baseUrl);
      const response = await this.fetchImpl(url, {
        headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(3000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.userId !== userId || !Array.isArray(receipt.keys)) return undefined;
      const keys: ApiKeyView[] = [];
      for (const row of receipt.keys) {
        const key = parseApiKeyView(row);
        if (!key) return undefined;
        keys.push(key);
      }
      return keys;
    } catch {
      return undefined;
    }
  }

  async revokeProfileApiKey(userId: number, keyId: number): Promise<boolean> {
    const url = new URL(`/internal/v1/auth/users/${userId}/api-keys/${keyId}`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "DELETE", headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust API key revocation failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.userId !== userId || receipt.keyId !== keyId || typeof receipt.deleted !== "boolean") {
      throw new Error("Invalid Rust API key revocation response after dispatch");
    }
    return receipt.deleted;
  }

  async touchApiKey(id: number, keyHash: string, usedAt: Date): Promise<boolean> {
    const response = await this.fetchImpl(new URL("/internal/v1/auth/api-key-use", this.baseUrl), {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ id, keyHash, usedAt: usedAt.toISOString(), timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone }),
      redirect: "error", signal: AbortSignal.timeout(3000),
    });
    if (!response.ok) throw new Error("Rust API key usage write failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.id !== id || typeof receipt.updated !== "boolean") {
      throw new Error("Invalid Rust API key usage write response after dispatch");
    }
    return receipt.updated;
  }

  async saveStoredFailureAnalysis(projectId: string, runId: number, resultId: string, analysis: ExtensionFailureAnalysisWrite): Promise<boolean> {
    const body = JSON.stringify(analysis);
    if (!Number.isFinite(analysis.confidence) || Buffer.byteLength(body) > 2 * 1024 * 1024) return false;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/runs/${runId}/failure-analyses/${encodeURIComponent(resultId)}`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body, redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust failure analysis write failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.projectId !== projectId || receipt.runId !== runId || receipt.resultId !== resultId
      || typeof receipt.id !== "number" || !Number.isSafeInteger(receipt.id) || receipt.id <= 0) {
      throw new Error("Invalid Rust failure analysis write response after dispatch");
    }
    return true;
  }

  async getStoredFailureAnalysis(projectId: string, runId: number, resultId: string): Promise<unknown | null | undefined> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/runs/${runId}/failure-analyses/${encodeURIComponent(resultId)}`, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || receipt.runId !== runId || receipt.resultId !== resultId) return undefined;
      if (receipt.analysis === null) return null;
      const analysis = receipt.analysis;
      if (!isRecord(analysis) || analysis.testResultId !== resultId || !Number.isInteger(analysis.id)
        || typeof analysis.generatedAt !== "string" || typeof analysis.summary !== "string"
        || typeof analysis.model !== "string" || !Array.isArray(analysis.likelyRootCauses) || !Array.isArray(analysis.evidence)) return undefined;
      const generatedAt = new Date(analysis.generatedAt);
      return Number.isFinite(generatedAt.getTime()) ? { ...analysis, generatedAt: generatedAt.toISOString() } : undefined;
    } catch {
      return undefined;
    }
  }

  async getKnowledgeBaseArticle(projectId: string, slug: string): Promise<RustKnowledgeBaseArticle | null | undefined> {
    if (!projectId || projectId.length > 64 || !slug || slug.length > 255) return undefined;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/kb/articles/${encodeURIComponent(slug)}`, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token },
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || !Object.prototype.hasOwnProperty.call(receipt, "article")) return undefined;
      if (receipt.article === null) return null;
      const article = parseRustKnowledgeBaseArticle(receipt.article);
      if (!article || article.projectId !== projectId || article.slug !== slug) return undefined;
      return article;
    } catch {
      return undefined;
    }
  }

  async listKnowledgeBaseArticles(projectId: string, category?: string): Promise<RustKnowledgeBaseArticle[] | undefined> {
    if (!projectId || projectId.length > 64) return undefined;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/kb/articles`, this.baseUrl);
    if (category) url.searchParams.set("category", category);
    try {
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token },
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || !Array.isArray(receipt.articles)) return undefined;
      const articles = receipt.articles.map(parseRustKnowledgeBaseArticle);
      if (articles.some((article) => !article || article.projectId !== projectId)) return undefined;
      return articles as RustKnowledgeBaseArticle[];
    } catch {
      return undefined;
    }
  }

  async listKnowledgeBaseCategories(projectId: string): Promise<Array<{ category: string; count: number }> | undefined> {
    if (!projectId || projectId.length > 64) return undefined;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/kb/categories`, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token },
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || !Array.isArray(receipt.categories)) return undefined;
      const categories: Array<{ category: string; count: number }> = [];
      for (const entry of receipt.categories) {
        if (!isRecord(entry) || typeof entry.category !== "string" || !Number.isInteger(entry.count) || (entry.count as number) < 0) return undefined;
        categories.push({ category: entry.category, count: entry.count as number });
      }
      return categories;
    } catch {
      return undefined;
    }
  }

  async getKnowledgeBaseStatusSnapshot(projectId: string): Promise<RustKnowledgeBaseStatusSnapshot | undefined> {
    if (!projectId || projectId.length > 64) return undefined;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/kb/status-snapshot`, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token },
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || !isRecord(receipt.snapshot)) return undefined;
      const snapshot = receipt.snapshot;
      if (snapshot.projectId !== projectId || !Number.isSafeInteger(snapshot.articleCount) || (snapshot.articleCount as number) < 0
        || (snapshot.lastGeneratedAt !== null && typeof snapshot.lastGeneratedAt !== "string")
        || (snapshot.indexVersion !== null && typeof snapshot.indexVersion !== "string")) return undefined;
      let lastGeneratedAt: string | null = null;
      if (typeof snapshot.lastGeneratedAt === "string") {
        const date = new Date(snapshot.lastGeneratedAt);
        if (!Number.isFinite(date.getTime())) return undefined;
        lastGeneratedAt = date.toISOString();
      }
      return {
        articleCount: snapshot.articleCount as number,
        lastGeneratedAt,
        indexVersion: snapshot.indexVersion as string | null,
      };
    } catch {
      return undefined;
    }
  }

  async getKbGenerationJob(projectId: string): Promise<string | null | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":")) return undefined;
    const url = new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/kb/generation-job", this.baseUrl);
    try {
      const response = await this.fetchImpl(url, { method: "POST", headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(5000) });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || (receipt.value !== null && typeof receipt.value !== "string")) return undefined;
      return receipt.value as string | null;
    } catch { return undefined; }
  }

  async getTestCoverageInventory(projectId: string): Promise<string | null | undefined> {
    return this.getTestCoverageValue(projectId, "inventory");
  }

  async getAiIndexCatalog(projectId: string, kind: "summary" | "full"): Promise<string | null | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":") || (kind !== "summary" && kind !== "full")) {
      return undefined;
    }
    try {
      const response = await this.fetchImpl(
        new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-catalog/${kind}`, this.baseUrl),
        { method: "GET", headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(5000) },
      );
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId
        || (receipt.value !== null && typeof receipt.value !== "string")) return undefined;
      if (typeof receipt.value === "string" && Buffer.byteLength(receipt.value) > 8 * 1024 * 1024) return undefined;
      return receipt.value as string | null;
    } catch { return undefined; }
  }

  async getAiIndexCatalogPair(projectId: string): Promise<{ projectId: string; summary: string; full: string; createdOrder: string | null } | undefined> {
    if (!terminalText(projectId, 64) || projectId.length === 0 || projectId.includes(":")) return undefined;
    try {
      const response = await this.fetchImpl(
        new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-catalog-pair`, this.baseUrl),
        { method: "GET", headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(5000) },
      );
      if (!response.ok) return undefined;
      const receipt: unknown = await readBoundedJson(response, MAX_CATALOG_PAIR_RESPONSE_BYTES);
      if (!isRecord(receipt) || receipt.projectId !== projectId
        || typeof receipt.summary !== "string" || typeof receipt.full !== "string"
        || (receipt.createdOrder !== null && !terminalCounter(receipt.createdOrder))
        || Buffer.byteLength(receipt.summary) > 8 * 1024 * 1024
        || Buffer.byteLength(receipt.full) > 8 * 1024 * 1024
        || !parseCatalogPair(receipt.summary, receipt.full)) return undefined;
      return {
        projectId,
        summary: receipt.summary,
        full: receipt.full,
        createdOrder: receipt.createdOrder as string | null,
      };
    } catch { return undefined; }
  }

  async computeAiIndexDocFrequency(projectId: string, chunks: readonly (readonly string[])[]): Promise<Array<{ token: string; count: number }> | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":") || !Array.isArray(chunks) || chunks.length > 16_384
      || !chunks.every((chunk) => Array.isArray(chunk) && chunk.every((token) => typeof token === "string"))) return undefined;
    const expected = new Map<string, number>();
    for (const chunk of chunks) {
      for (const token of new Set(chunk)) expected.set(token, (expected.get(token) ?? 0) + 1);
    }
    const body = JSON.stringify({ projectId, chunks });
    if (Buffer.byteLength(body) > 4 * 1024 * 1024) return undefined;
    try {
      const response = await this.fetchImpl(
        new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-doc-frequency`, this.baseUrl),
        {
          method: "POST",
          headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
          body,
          redirect: "error",
          signal: AbortSignal.timeout(5000),
        },
      );
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || !Array.isArray(receipt.entries)) return undefined;
      const expectedEntries = Array.from(expected.entries());
      if (receipt.entries.length !== expectedEntries.length) return undefined;
      const entries: Array<{ token: string; count: number }> = [];
      for (let index = 0; index < expectedEntries.length; index += 1) {
        const entry = receipt.entries[index];
        const [token, count] = expectedEntries[index]!;
        if (!isRecord(entry) || entry.token !== token || !Number.isSafeInteger(entry.count) || entry.count !== count) return undefined;
        entries.push({ token, count });
      }
      return entries;
    } catch { return undefined; }
  }

  async scoreAiIndexPathHints(projectId: string, filePaths: readonly string[], hints: readonly string[]): Promise<number[] | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":") || !Array.isArray(filePaths)
      || filePaths.length > 4096 || !filePaths.every((path) => typeof path === "string")
      || !Array.isArray(hints) || hints.length > 256 || !hints.every((hint) => typeof hint === "string")) return undefined;
    const normalizePath = (value: string) => value.replace(/\\/g, "/").replace(/^\.\//, "");
    const basename = (value: string) => normalizePath(value).split("/").pop() ?? value;
    const expected = filePaths.map((filePath) => {
      const path = normalizePath(filePath);
      const pathBasename = basename(filePath);
      return hints.reduce((bonus, hint) => {
        const normalized = normalizePath(hint);
        const matches = normalized === path || normalized.endsWith(`/${path}`) || path.endsWith(`/${normalized}`);
        return bonus + (matches || pathBasename === basename(hint) ? 15 : 0);
      }, 0);
    });
    const body = JSON.stringify({ projectId, filePaths, hints });
    if (Buffer.byteLength(body) > 1024 * 1024) return undefined;
    try {
      const response = await this.fetchImpl(
        new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-path-hints`, this.baseUrl),
        {
          method: "POST",
          headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
          body,
          redirect: "error",
          signal: AbortSignal.timeout(1000),
        },
      );
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || !Array.isArray(receipt.entries)
        || receipt.entries.length !== filePaths.length) return undefined;
      const scores: number[] = [];
      for (let index = 0; index < filePaths.length; index += 1) {
        const entry = receipt.entries[index];
        if (!isRecord(entry) || entry.filePath !== filePaths[index] || entry.bonus !== expected[index]) return undefined;
        scores.push(entry.bonus as number);
      }
      return scores;
    } catch { return undefined; }
  }

  async scoreAiRetrievalPathHints(projectId: string, filePaths: readonly string[], hints: readonly string[]): Promise<number[] | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":") || !Array.isArray(filePaths)
      || filePaths.length > 4096 || !filePaths.every((path) => typeof path === "string")
      || !Array.isArray(hints) || hints.length > 256 || !hints.every((hint) => typeof hint === "string")) return undefined;
    const expected = filePaths.map((filePath) =>
      hints.reduce((boost, hint) => boost + (filePath.includes(hint) ? 2 : 0), 0),
    );
    const body = JSON.stringify({ projectId, filePaths, hints });
    if (Buffer.byteLength(body) > 1024 * 1024) return undefined;
    try {
      const response = await this.fetchImpl(
        new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/ai/retrieval-path-hints", this.baseUrl),
        {
          method: "POST",
          headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
          body,
          redirect: "error",
          signal: AbortSignal.timeout(1000),
        },
      );
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || !Array.isArray(receipt.entries)
        || receipt.entries.length !== filePaths.length) return undefined;
      const scores: number[] = [];
      for (let index = 0; index < filePaths.length; index += 1) {
        const entry = receipt.entries[index];
        if (!isRecord(entry) || entry.filePath !== filePaths[index] || entry.boost !== expected[index]) return undefined;
        scores.push(entry.boost as number);
      }
      return scores;
    } catch { return undefined; }
  }

  async scoreAiRetrievalSymbolHints(
    projectId: string,
    chunks: readonly { filePath: string; content: string }[],
    hints: readonly string[],
  ): Promise<number[] | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":") || !Array.isArray(chunks)
      || chunks.length > 4096 || !chunks.every((chunk) => isRecord(chunk) && typeof chunk.filePath === "string"
        && chunk.filePath.length <= 16 * 1024 && Buffer.byteLength(chunk.filePath) <= 16 * 1024
        && typeof chunk.content === "string" && chunk.content.length <= 16 * 1024 && Buffer.byteLength(chunk.content) <= 16 * 1024)
      || !Array.isArray(hints) || hints.length > 256 || !hints.every((hint) => typeof hint === "string"
        && hint.length <= 16 * 1024 && Buffer.byteLength(hint) <= 16 * 1024)) return undefined;
    try {
      const requestChunks = chunks.map(({ filePath, content }) => ({ filePath, content }));
      let encodedBytes = Buffer.byteLength(JSON.stringify({ projectId, chunks: [], hints: [] }));
      for (let index = 0; index < requestChunks.length; index += 1) {
        encodedBytes += Buffer.byteLength(JSON.stringify(requestChunks[index]!)) + (index === 0 ? 0 : 1);
        if (encodedBytes > 8 * 1024 * 1024) return undefined;
      }
      for (let index = 0; index < hints.length; index += 1) {
        encodedBytes += Buffer.byteLength(JSON.stringify(hints[index])) + (index === 0 ? 0 : 1);
        if (encodedBytes > 8 * 1024 * 1024) return undefined;
      }
      const expected = requestChunks.map(({ content }) =>
        hints.reduce((bonus, hint) => bonus + (content.includes(hint) ? 3 : 0), 0),
      );
      const body = JSON.stringify({ projectId, chunks: requestChunks, hints });
      if (Buffer.byteLength(body) > 8 * 1024 * 1024) return undefined;
      const response = await this.fetchImpl(
        new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/ai/retrieval-symbol-hints", this.baseUrl),
        {
          method: "POST",
          headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
          body,
          redirect: "error",
          signal: AbortSignal.timeout(1000),
        },
      );
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || !Array.isArray(receipt.entries)
        || receipt.entries.length !== requestChunks.length) return undefined;
      const bonuses: number[] = [];
      for (let index = 0; index < requestChunks.length; index += 1) {
        const chunk = requestChunks[index]!;
        const entry = receipt.entries[index];
        if (!isRecord(entry) || entry.filePath !== chunk.filePath || entry.bonus !== expected[index]) return undefined;
        bonuses.push(entry.bonus as number);
      }
      return bonuses;
    } catch { return undefined; }
  }

  async verifyAiIndexJobTransition(
    input: {
      projectId: string;
      jobId: string;
      sequence: number;
      before: unknown;
      event: unknown;
      expectedAfter: unknown;
    },
  ): Promise<boolean> {
    const { projectId, jobId, sequence, before, event, expectedAfter } = input;
    if (!projectId || projectId.length > 64 || projectId.includes(":")
      || !jobId || jobId.length > 128 || !Number.isSafeInteger(sequence) || sequence < 0
      || !isRecord(before) || before.projectId !== projectId || before.id !== jobId
      || !isRecord(expectedAfter) || expectedAfter.projectId !== projectId || expectedAfter.id !== jobId
      || !isRecord(event)) return false;
    if (sequence === 0 && (Object.keys(event).length > 0 || stableJsonStringify(before) !== stableJsonStringify(expectedAfter))) return false;
    const body = JSON.stringify({ projectId, jobId, sequence, before, event });
    if (Buffer.byteLength(body) > 1024 * 1024) return false;
    try {
      const response = await this.fetchImpl(
        new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/ai/index-job-transition", this.baseUrl),
        {
          method: "POST",
          headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
          body,
          redirect: "error",
          signal: AbortSignal.timeout(1000),
        },
      );
      if (!response.ok) return false;
      const receipt: unknown = await response.json();
      return isRecord(receipt) && receipt.projectId === projectId && receipt.jobId === jobId
        && receipt.sequence === sequence && stableJsonStringify(receipt.after) === stableJsonStringify(expectedAfter);
    } catch { return false; }
  }

  async persistAiIndexJobTransition(
    input: {
      projectId: string;
      jobId: string;
      sequence: number;
      before: unknown;
      event: unknown;
      expectedAfter: unknown;
    },
  ): Promise<boolean> {
    const { projectId, jobId, sequence, before, event, expectedAfter } = input;
    if (!projectId || projectId.length > 64 || projectId.includes(":")
      || !jobId || jobId.length > 128 || !Number.isSafeInteger(sequence) || sequence < 0
      || !isRecord(before) || before.projectId !== projectId || before.id !== jobId
      || !isRecord(expectedAfter) || expectedAfter.projectId !== projectId || expectedAfter.id !== jobId
      || !isRecord(event)) return false;
    if (sequence === 0 && (Object.keys(event).length > 0 || stableJsonStringify(before) !== stableJsonStringify(expectedAfter))) return false;
    const body = JSON.stringify({ projectId, jobId, sequence, before, event, expectedAfter });
    if (Buffer.byteLength(body) > 1024 * 1024) return false;
    try {
      const response = await this.fetchImpl(
        new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-job-state`, this.baseUrl),
        {
          method: "POST",
          headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
          body,
          redirect: "error",
          signal: AbortSignal.timeout(1000),
        },
      );
      if (!response.ok) return false;
      const receipt: unknown = await response.json();
      return isRecord(receipt) && receipt.projectId === projectId && receipt.jobId === jobId
        && receipt.sequence === sequence && stableJsonStringify(receipt.after) === stableJsonStringify(expectedAfter);
    } catch { return false; }
  }

  async getIndexJobTerminal(projectId: string, jobId: string): Promise<IndexJobTerminalReceipt | undefined> {
    if (!validTerminalPath(projectId, jobId)) return undefined;
    try {
      const response = await this.fetchImpl(new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-jobs/${encodeURIComponent(jobId)}/terminal`, this.baseUrl), {
        method: "GET", headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(1000),
      });
      if (!response.ok) return undefined;
      return validateIndexJobTerminalReceipt(await response.json(), projectId, jobId);
    } catch { return undefined; }
  }

  /**
   * The digest contract uses nonnegative safe-integer counts and progress in Bun and Rust.
   * undefined means there is no matching receipt, including when the dispatched write may
   * still commit. Callers must not use the legacy publisher after an unresolved result.
   */
  async finalizeIndexJob(input: IndexJobTerminalRequest): Promise<IndexJobTerminalReceipt | undefined> {
    let prepared: ReturnType<typeof prepareIndexJobTerminal>;
    try { prepared = prepareIndexJobTerminal(input); } catch { return undefined; }
    if (!prepared) return undefined;
    const { projectId, jobId, fence, status, snapshot, body, digest } = prepared;
    const sameReceipt = (receipt: IndexJobTerminalReceipt | undefined): receipt is IndexJobTerminalReceipt =>
      receipt?.requestDigest === digest && receipt.fence === fence && receipt.status === status
      && stableJsonStringify(receipt.state) === snapshot;
    try {
      const response = await this.fetchImpl(new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-jobs/${encodeURIComponent(jobId)}/terminal`, this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" }, body, redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (response.ok) {
        const receipt = validateIndexJobTerminalReceipt(await response.json(), projectId, jobId);
        if (sameReceipt(receipt)) return receipt;
      }
    } catch { /* An ambiguous write cannot be safely retried. */ }
    const receipt = await this.getIndexJobTerminal(projectId, jobId);
    return sameReceipt(receipt) ? receipt : undefined;
  }

  async enqueueAiIndexJob(input: {
    projectId: string;
    jobId: string;
    repositoryIds?: string[];
    state: unknown;
  }): Promise<boolean> {
    const { projectId, jobId, state } = input;
    const repositoryIds = input.repositoryIds === undefined ? null : input.repositoryIds;
    const progress = isRecord(state) && isRecord(state.progress) ? state.progress : undefined;
    if (!projectId || projectId.length > 64 || projectId.includes(":")
      || !jobId || jobId.length > 128
      || (repositoryIds !== null && (!Array.isArray(repositoryIds) || repositoryIds.length > 8192
        || !repositoryIds.every((id) => typeof id === "string" && id.length <= 1024)))
      || !isRecord(state) || state.projectId !== projectId || state.id !== jobId || state.status !== "queued"
      || typeof state.startedAt !== "string" || !state.startedAt || state.startedAt.length > 64
      || !progress || progress.phase !== "queued" || progress.current !== 0 || progress.total !== 0) return false;

    const body = JSON.stringify({ projectId, jobId, repositoryIds, state });
    if (Buffer.byteLength(body) > 1024 * 1024) return false;
    const matchesReceipt = (value: unknown): boolean => isRecord(value)
      && value.projectId === projectId
      && value.jobId === jobId
      && typeof value.createdOrder === "string"
      && /^[1-9]\d*$/.test(value.createdOrder)
      && stableJsonStringify(value.repositoryIds) === stableJsonStringify(repositoryIds)
      && stableJsonStringify(value.state) === stableJsonStringify(state);
    const reconcile = async (): Promise<boolean> => {
      try {
        const response = await this.fetchImpl(
          new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-jobs/${encodeURIComponent(jobId)}`, this.baseUrl),
          {
            method: "GET",
            headers: { Authorization: "Bearer " + this.token },
            redirect: "error",
            signal: AbortSignal.timeout(1000),
          },
        );
        if (!response.ok) return false;
        return matchesReceipt(await response.json());
      } catch { return false; }
    };

    try {
      const response = await this.fetchImpl(
        new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-jobs`, this.baseUrl),
        {
          method: "POST",
          headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
          body,
          redirect: "error",
          signal: AbortSignal.timeout(1000),
        },
      );
      if (response.ok && matchesReceipt(await response.json())) return true;
    } catch { /* Reconcile after an ambiguous response without repeating the insert. */ }
    return reconcile();
  }

  async trySetAiIndexCatalog(projectId: string, kind: "summary" | "full", value: string): Promise<boolean> {
    if (!projectId || projectId.length > 64 || projectId.includes(":") || (kind !== "summary" && kind !== "full")) {
      return false;
    }
    let parsed: unknown;
    try { parsed = JSON.parse(value); } catch { return false; }
    if (!isRecord(parsed) || typeof parsed.generatedAt !== "string" || !parsed.generatedAt
      || !Array.isArray(parsed.repositoryIds) || !parsed.repositoryIds.every((id) => typeof id === "string")) return false;
    const repositoryIds = parsed.repositoryIds as string[];
    if (kind === "summary") {
      if (!Number.isSafeInteger(parsed.chunkCount) || (parsed.chunkCount as number) < 0) return false;
    } else if (!Array.isArray(parsed.chunks) || !parsed.chunks.every((chunk) => isRecord(chunk)
      && typeof chunk.filePath === "string" && typeof chunk.content === "string"
      && Number.isSafeInteger(chunk.chunkIndex) && (chunk.chunkIndex as number) >= 0
      && Array.isArray(chunk.tokens) && chunk.tokens.every((item) => typeof item === "string")
      && typeof chunk.repositoryId === "string" && repositoryIds.includes(chunk.repositoryId))) return false;
    const body = JSON.stringify({ value });
    if (Buffer.byteLength(body) > 8 * 1024 * 1024) return false;
    const response = await this.fetchImpl(
      new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/ai/index-catalog/${kind}`, this.baseUrl),
      {
        method: "PUT",
        headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body,
        redirect: "error",
        signal: AbortSignal.timeout(5000),
      },
    );
    if (response.status !== 204) {
      throw new Error(`Rust AI index catalog write failed with HTTP ${response.status}`);
    }
    return true;
  }

  async setCoverageInventory(projectId: string, value: string): Promise<void> {
    if (!projectId || projectId.length > 64 || projectId.includes(":")) {
      throw new Error("Invalid project ID for Rust coverage inventory write");
    }
    const body = JSON.stringify({ projectId, value });
    if (Buffer.byteLength(body) > 8 * 1024 * 1024) {
      throw new Error("Rust coverage inventory write exceeds the request size limit");
    }
    const response = await this.fetchImpl(
      new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-coverage/inventory", this.baseUrl),
      {
        method: "PUT",
        headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body,
        redirect: "error",
        signal: AbortSignal.timeout(5000),
      },
    );
    if (response.status !== 204) {
      throw new Error(`Rust coverage inventory write failed with HTTP ${response.status}`);
    }
  }

  async rebuildCoverageInventory(input: RustCoverageInventoryRebuildInput): Promise<RustCoverageInventory> {
    const { projectId } = input;
    if (!projectId || projectId.length > 64 || projectId.includes(":")) {
      throw new Error("Invalid project ID for Rust coverage inventory rebuild");
    }
    const body = JSON.stringify(input);
    if (Buffer.byteLength(body) > 4 * 1024 * 1024) {
      throw new Error("Rust coverage inventory rebuild exceeds the request size limit");
    }
    const response = await this.fetchImpl(
      new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-coverage/inventory/rebuild", this.baseUrl),
      {
        method: "POST",
        headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body,
        redirect: "error",
        signal: AbortSignal.timeout(30000),
      },
    );
    if (!response.ok) {
      throw new Error(`Rust coverage inventory rebuild failed with HTTP ${response.status}`);
    }
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.projectId !== projectId
      || !Number.isSafeInteger(receipt.indexedTestFiles) || (receipt.indexedTestFiles as number) < 0
      || receipt.indexedTestFiles !== input.indexedTestFiles
      || !Number.isSafeInteger(receipt.totalUnits) || (receipt.totalUnits as number) !== input.units.length
      || (receipt.totalUnits as number) !== (Array.isArray(receipt.units) ? receipt.units.length : -1)
      || !Array.isArray(receipt.units) || receipt.units.length > 1000
      || typeof receipt.generatedAt !== "string" || !Number.isFinite(Date.parse(receipt.generatedAt))) {
      throw new Error("Rust coverage inventory rebuild returned an invalid receipt");
    }
    const evidenceFields = ["codePresence", "indexedTestPresence", "testPresence", "executionFreshness", "executionStability", "assertionDepth", "incidentLink"] as const;
    const units: RustCoverageInventory["units"] = [];
    for (const [index, unit] of receipt.units.entries()) {
      const expected = input.units[index];
      const evidence = isRecord(unit) ? unit.evidence : undefined;
      if (!isRecord(unit) || typeof unit.unitId !== "string" || typeof unit.displayName !== "string"
        || typeof unit.moduleKey !== "string" || typeof unit.isCritical !== "boolean"
        || (unit.unitType !== "api_endpoint" && unit.unitType !== "domain_operation" && unit.unitType !== "ui_flow")
        || !isRecord(evidence)
        || !expected || unit.unitId !== expected.unitId || unit.unitType !== expected.unitType
        || unit.moduleKey !== expected.moduleKey || unit.displayName !== expected.displayName || unit.isCritical !== expected.isCritical
        || evidenceFields.some((field) => typeof evidence[field] !== "number"
          || !Number.isFinite(evidence[field]) || evidence[field] < 0 || evidence[field] > 1)) {
        throw new Error("Rust coverage inventory rebuild returned an invalid unit");
      }
      units.push({
        unitId: unit.unitId,
        unitType: unit.unitType,
        moduleKey: unit.moduleKey,
        displayName: unit.displayName,
        isCritical: unit.isCritical,
        evidence: {
          codePresence: evidence.codePresence as number,
          indexedTestPresence: evidence.indexedTestPresence as number,
          testPresence: evidence.testPresence as number,
          executionFreshness: evidence.executionFreshness as number,
          executionStability: evidence.executionStability as number,
          assertionDepth: evidence.assertionDepth as number,
          incidentLink: evidence.incidentLink as number,
        },
      });
    }
    return {
      projectId,
      indexedTestFiles: receipt.indexedTestFiles as number,
      totalUnits: receipt.totalUnits as number,
      units,
      generatedAt: receipt.generatedAt,
    };
  }

  async getTestCoverageRecommendations(projectId: string): Promise<string | null | undefined> {
    return this.getTestCoverageValue(projectId, "recommendations");
  }

  async setCoverageRecommendations(projectId: string, value: string): Promise<void> {
    if (!projectId || projectId.length > 64 || projectId.includes(":")) {
      throw new Error("Invalid project ID for Rust coverage recommendations write");
    }
    const body = JSON.stringify({ projectId, value });
    if (Buffer.byteLength(body) > 8 * 1024 * 1024) {
      throw new Error("Rust coverage recommendations write exceeds the request size limit");
    }
    const response = await this.fetchImpl(
      new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-coverage/recommendations", this.baseUrl),
      {
        method: "PUT",
        headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body,
        redirect: "error",
        signal: AbortSignal.timeout(5000),
      },
    );
    if (response.status !== 204) {
      throw new Error(`Rust coverage recommendations write failed with HTTP ${response.status}`);
    }
  }

  async getCoverageSummaryAggregate(projectId: string): Promise<RustCoverageSummaryAggregate | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":")) return undefined;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/test-coverage/summary-aggregate`, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token },
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || !isRecord(receipt.aggregate)) return undefined;
      const aggregate = receipt.aggregate;
      const values = [aggregate.weightedCoverageSum, aggregate.riskWeightSum, aggregate.confidenceWeightedSum];
      if (!values.every((value) => typeof value === "number" && Number.isFinite(value) && value >= 0 && !Object.is(value, -0))
        || !Number.isInteger(aggregate.totalUnits) || (aggregate.totalUnits as number) < 0 || (aggregate.totalUnits as number) > 100_000
        || !Number.isInteger(aggregate.coveredUnits) || (aggregate.coveredUnits as number) < 0
        || (aggregate.coveredUnits as number) > (aggregate.totalUnits as number)) return undefined;
      const [weightedCoverageSum, riskWeightSum, confidenceWeightedSum] = values as number[];
      const tolerance = Math.max(1, riskWeightSum) * 1e-12;
      if (riskWeightSum > (aggregate.totalUnits as number) * 1.5 + tolerance
        || weightedCoverageSum > riskWeightSum + tolerance
        || confidenceWeightedSum > riskWeightSum + tolerance
        || ((aggregate.totalUnits as number) === 0 && (riskWeightSum !== 0 || weightedCoverageSum !== 0 || confidenceWeightedSum !== 0))
        || ((aggregate.totalUnits as number) > 0 && riskWeightSum <= 0)) return undefined;
      return {
        weightedCoverageSum,
        riskWeightSum,
        confidenceWeightedSum,
        totalUnits: aggregate.totalUnits as number,
        coveredUnits: aggregate.coveredUnits as number,
      };
    } catch {
      return undefined;
    }
  }

  async getCoverageBreakdown(projectId: string): Promise<RustCoverageBreakdownItem[] | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":")) return undefined;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/test-coverage/breakdown`, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token },
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || !Array.isArray(receipt.breakdown)
        || receipt.breakdown.length > 100_000) return undefined;
      const evidenceFields = ["codePresence", "indexedTestPresence", "testPresence", "executionFreshness", "executionStability", "assertionDepth", "incidentLink"] as const;
      const output: RustCoverageBreakdownItem[] = [];
      for (const candidate of receipt.breakdown) {
        if (!isRecord(candidate) || typeof candidate.unitId !== "string" || typeof candidate.displayName !== "string"
          || typeof candidate.moduleKey !== "string" || !isRecord(candidate.evidence)) return undefined;
        const scores = [candidate.effectiveCoverage, candidate.riskWeight, candidate.unitConfidence];
        if (!scores.every((score) => typeof score === "number" && Number.isFinite(score) && score >= 0 && !Object.is(score, -0))
          || (candidate.effectiveCoverage as number) > 1 || (candidate.riskWeight as number) < 0.2
          || (candidate.riskWeight as number) > 1.5 || (candidate.unitConfidence as number) > 1) return undefined;
        const evidence = candidate.evidence;
        if (!evidenceFields.every((field) => typeof evidence[field] === "number"
          && Number.isFinite(evidence[field]) && (evidence[field] as number) >= 0
          && (evidence[field] as number) <= 1 && !Object.is(evidence[field], -0))) return undefined;
        output.push({
          unitId: candidate.unitId,
          displayName: candidate.displayName,
          moduleKey: candidate.moduleKey,
          effectiveCoverage: candidate.effectiveCoverage as number,
          riskWeight: candidate.riskWeight as number,
          unitConfidence: candidate.unitConfidence as number,
          evidence: evidence as RustCoverageBreakdownItem["evidence"],
        });
      }
      return output;
    } catch {
      return undefined;
    }
  }

  async getCoverageModuleAggregates(projectId: string): Promise<RustCoverageModuleAggregate[] | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":")) return undefined;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/test-coverage/module-aggregates`, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token },
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || !Array.isArray(receipt.aggregates)
        || receipt.aggregates.length > 100_000) return undefined;
      const output: RustCoverageModuleAggregate[] = [];
      const moduleKeys = new Set<string>();
      for (const candidate of receipt.aggregates) {
        if (!isRecord(candidate) || typeof candidate.moduleKey !== "string"
          || moduleKeys.has(candidate.moduleKey)
          || !Number.isInteger(candidate.total) || (candidate.total as number) <= 0 || (candidate.total as number) > 100_000
          || !Number.isInteger(candidate.covered) || (candidate.covered as number) < 0
          || (candidate.covered as number) > (candidate.total as number)) return undefined;
        const sums = [candidate.coverageSum, candidate.weightSum, candidate.confidenceSum];
        if (!sums.every((sum) => typeof sum === "number" && Number.isFinite(sum) && sum >= 0 && !Object.is(sum, -0))) return undefined;
        const [coverageSum, weightSum, confidenceSum] = sums as number[];
        const tolerance = Math.max(1, weightSum) * 1e-12;
        if (weightSum <= 0 || weightSum > (candidate.total as number) * 1.5 + tolerance
          || coverageSum > weightSum + tolerance || confidenceSum > (candidate.total as number) + tolerance) return undefined;
        moduleKeys.add(candidate.moduleKey);
        output.push({
          moduleKey: candidate.moduleKey,
          coverageSum,
          weightSum,
          total: candidate.total as number,
          covered: candidate.covered as number,
          confidenceSum,
        });
      }
      return output;
    } catch {
      return undefined;
    }
  }

  async getCoverageGaps(projectId: string): Promise<RustCoverageGapItem[] | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":")) return undefined;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/test-coverage/gaps`, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token },
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || !Array.isArray(receipt.gaps)
        || receipt.gaps.length > 100_000) return undefined;
      const output: RustCoverageGapItem[] = [];
      const priorities = new Set(["critical", "high", "medium", "low"]);
      for (const candidate of receipt.gaps) {
        if (!isRecord(candidate) || typeof candidate.unitId !== "string"
          || typeof candidate.displayName !== "string" || typeof candidate.moduleKey !== "string"
          || typeof candidate.reason !== "string" || typeof candidate.priority !== "string"
          || !priorities.has(candidate.priority)) return undefined;
        const coverage = candidate.effectiveCoverage;
        const risk = candidate.riskWeight;
        if (typeof coverage !== "number" || !Number.isFinite(coverage) || coverage < 0 || coverage > 1 || Object.is(coverage, -0)
          || typeof risk !== "number" || !Number.isFinite(risk) || risk < 0.2 || risk > 1.5 || Object.is(risk, -0)) return undefined;
        output.push({
          unitId: candidate.unitId,
          displayName: candidate.displayName,
          moduleKey: candidate.moduleKey,
          effectiveCoverage: coverage,
          riskWeight: risk,
          priority: candidate.priority as RustCoverageGapItem["priority"],
          reason: candidate.reason,
        });
      }
      return output;
    } catch {
      return undefined;
    }
  }

  private async getTestCoverageValue(projectId: string, kind: "inventory" | "recommendations"): Promise<string | null | undefined> {
    if (!projectId || projectId.length > 64 || projectId.includes(":")) return undefined;
    const url = new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-coverage/" + kind, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        method: "POST", headers: { Authorization: "Bearer " + this.token },
        redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId
        || (receipt.value !== null && typeof receipt.value !== "string")) return undefined;
      return receipt.value as string | null;
    } catch {
      return undefined;
    }
  }

  async buildFailureAnalysisPrompt(projectId: string, testRunId: number, resultId: string, input: { testName: string; failureMessage: string; stackTrace: string; evidence: Array<{ source: string; title: string; uri: string; relevanceScore: number; snippet?: string }> }): Promise<string | undefined> {
    if (!projectId || projectId.trim() !== projectId || projectId.length > 64 || !resultId || resultId.trim() !== resultId || !Number.isSafeInteger(testRunId) || testRunId <= 0) return undefined;
    const prefix = (value: string, limit: number): string | undefined => {
      if (value.length > limit && limit > 0 && value.charCodeAt(limit - 1) >= 0xd800 && value.charCodeAt(limit - 1) <= 0xdbff && value.charCodeAt(limit) >= 0xdc00 && value.charCodeAt(limit) <= 0xdfff) return undefined;
      return value.slice(0, limit);
    };
    const failureMessage = prefix(input.failureMessage, 2000);
    const stackTrace = prefix(input.stackTrace, 4000);
    if (failureMessage === undefined || stackTrace === undefined) return undefined;
    const evidence: Array<{ source: string; title: string; uri: string; relevanceScore: number; snippet?: string }> = [];
    for (const item of input.evidence.slice(0, 10)) {
      if (!Number.isFinite(item.relevanceScore)) return undefined;
      const snippet = item.snippet === undefined ? undefined : prefix(item.snippet, 500);
      if (item.snippet !== undefined && snippet === undefined) return undefined;
      evidence.push({ source: item.source, title: item.title, uri: item.uri, relevanceScore: item.relevanceScore, ...(snippet === undefined ? {} : { snippet }) });
    }
    const body = JSON.stringify({ projectId, testRunId, resultId, testName: input.testName, failureMessage, stackTrace, evidence });
    if (Buffer.byteLength(body) > 1024 * 1024) return undefined;
    try {
      const response = await this.fetchImpl(new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/runs/${testRunId}/results/${encodeURIComponent(resultId)}/ai/failure-prompt`, this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body, redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      return isRecord(receipt) && receipt.projectId === projectId && receipt.testRunId === testRunId && receipt.resultId === resultId && typeof receipt.prompt === "string" ? receipt.prompt : undefined;
    } catch { return undefined; }
  }

  async parseFailureProviderReply(content: string): Promise<ExtensionParsedFailureAnalysis | undefined> {
    const body = JSON.stringify({ content });
    if (Buffer.byteLength(body) > 2 * 1024 * 1024) return undefined;
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/ai/parse-failure-reply", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body, redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || !isRecord(receipt.analysis)) return undefined;
      const { summary, likelyRootCauses, confidence } = receipt.analysis;
      if (typeof summary !== "string" || !Array.isArray(likelyRootCauses)
        || !likelyRootCauses.every((cause) => typeof cause === "string")
        || (confidence !== null && typeof confidence !== "number")) return undefined;
      return { summary, likelyRootCauses, confidence };
    } catch {
      return undefined;
    }
  }

  async synthesizeFailureEvidence(
    evidence: ReadonlyArray<{ source: string; title: string }>,
    runId: number,
  ): Promise<{ summary: string; likelyRootCauses: string[] } | undefined> {
    const run = String(runId);
    const body = JSON.stringify({ runId: run, evidence: evidence.map(({ source, title }) => ({ source, title })) });
    if (!Number.isFinite(runId) || Buffer.byteLength(body) > 2 * 1024 * 1024) return undefined;
    try {
      const response = await this.fetchImpl(new URL("/internal/v1/ai/failure-synthesis", this.baseUrl), {
        method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body, redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.runId !== run || typeof receipt.summary !== "string"
        || !Array.isArray(receipt.likelyRootCauses)
        || receipt.likelyRootCauses.length !== Math.max(1, Math.min(5, evidence.length))
        || !receipt.likelyRootCauses.every((entry) => typeof entry === "string")) return undefined;
      return { summary: receipt.summary, likelyRootCauses: receipt.likelyRootCauses };
    } catch {
      return undefined;
    }
  }

  async getRunAttachment(projectId: string, runId: number, attachmentId: string): Promise<RunAttachment | null | undefined> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/runs/${runId}/attachments/${encodeURIComponent(attachmentId)}`, this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(5000),
      });
      if (!response.ok) return undefined;
      const receipt: unknown = await response.json();
      if (!isRecord(receipt) || receipt.projectId !== projectId || receipt.runId !== runId) return undefined;
      if (receipt.attachment === null) return null;
      const payload = receipt.attachment;
      if (!isRecord(payload) || payload.id !== attachmentId || typeof payload.name !== "string"
        || typeof payload.type !== "string" || (payload.source !== null && typeof payload.source !== "string")) {
        return undefined;
      }
      const optionalStrings = ["storageType", "storageBucket", "storageConnectionId", "objectKey", "checksum"] as const;
      for (const field of optionalStrings) {
        if (payload[field] != null && typeof payload[field] !== "string") return undefined;
      }
      if (payload.size != null && typeof payload.size !== "number") return undefined;
      let content: Buffer | string | null;
      if (typeof payload.contentBase64 === "string") {
        content = Buffer.from(payload.contentBase64, "base64");
      } else if (typeof payload.contentText === "string") {
        content = payload.contentText;
      } else if (payload.contentBase64 === null || payload.contentText === null) {
        content = null;
      } else {
        return undefined;
      }
      return { ...(payload as Omit<RunAttachment, "content">), content };
    } catch {
      return undefined;
    }
  }

  async deleteAllureMergeResults(projectId: string, runId: number, names: string[]): Promise<number | undefined> {
    const body = JSON.stringify({ projectId, runId, names });
    // Axum's JSON body limit is 2 MiB. Select Bun before sending a larger batch.
    if (Buffer.byteLength(body) > 2 * 1024 * 1024) return undefined;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/allure-merge-delete`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body,
      redirect: "error",
      signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust Allure merge deletion failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.projectId !== projectId || receipt.runId !== runId
      || typeof receipt.deleted !== "number" || !Number.isSafeInteger(receipt.deleted) || receipt.deleted < 0) {
      throw new Error("Invalid Rust Allure merge deletion response after dispatch");
    }
    return receipt.deleted;
  }

  async createAllureResultAttachment(attachment: AllureResultAttachment): Promise<boolean> {
    const { content, ...metadata } = attachment;
    const body = JSON.stringify({ ...metadata, contentBase64: content?.toString("base64") ?? null });
    // The caller can use Bun only if the request has not been dispatched.
    if (Buffer.byteLength(body) > 3 * 1024 * 1024) return false;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(metadata.projectId)}/allure-result-attachments`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body,
      redirect: "error",
      signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust Allure result attachment write failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.projectId !== metadata.projectId || receipt.runId !== metadata.runId
      || receipt.resultId !== metadata.resultId || receipt.id !== metadata.attachmentId) {
      throw new Error("Invalid Rust Allure result attachment response after dispatch");
    }
    return true;
  }

  async updateAllureInlineContent(metadata: AllureInlineContent, content: Buffer): Promise<void> {
    const url = new URL(
      `/internal/v1/projects/${encodeURIComponent(metadata.projectId)}/runs/${metadata.runId}/allure-attachment-content/${metadata.storageMode}/${encodeURIComponent(metadata.attachmentId)}`,
      this.baseUrl,
    );
    url.searchParams.set("contentType", metadata.contentType);
    if (metadata.checksum) url.searchParams.set("checksum", metadata.checksum);
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/octet-stream" },
      body: Uint8Array.from(content),
      redirect: "error",
      signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust Allure inline content write failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.projectId !== metadata.projectId
      || receipt.runId !== metadata.runId || receipt.id !== metadata.attachmentId) {
      throw new Error("Invalid Rust Allure inline content response after dispatch");
    }
  }

  async updateAllureObjectMetadata(metadata: AllureObjectMetadata): Promise<void> {
    const url = new URL(
      `/internal/v1/projects/${encodeURIComponent(metadata.projectId)}/allure-object-metadata`,
      this.baseUrl,
    );
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify(metadata),
      redirect: "error",
      signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust Allure object metadata update failed after dispatch");
    const receipt: unknown = await response.json();
    if (!isRecord(receipt) || receipt.projectId !== metadata.projectId
      || receipt.runId !== metadata.runId || receipt.id !== metadata.attachmentId) {
      throw new Error("Invalid Rust Allure object metadata response after dispatch");
    }
  }

  async createAllureAttachmentReference(reference: AllureAttachmentReference): Promise<string> {
    const url = new URL(
      `/internal/v1/projects/${encodeURIComponent(reference.projectId)}/allure-attachment-references`,
      this.baseUrl,
    );
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify(reference),
      redirect: "error",
      signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust Allure attachment reference write failed after dispatch");
    const value: unknown = await response.json();
    const idFormat = reference.storageMode === "test_attachment"
      ? /^[a-f\d]{8}-(?:[a-f\d]{4}-){3}[a-f\d]{12}$/i
      : /^[1-9]\d*$/;
    if (!isRecord(value) || value.projectId !== reference.projectId || value.stepId !== reference.stepId
      || value.resultId !== reference.resultId || typeof value.id !== "string" || !idFormat.test(value.id)) {
      throw new Error("Invalid Rust Allure attachment reference response after dispatch");
    }
    return value.id;
  }

  async createAllureStep(scope: { projectId: string; runId: number }, step: TestStep): Promise<string> {
    const { projectId, runId } = scope;
    const resultId = step.testResult.id;
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/allure-steps`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({
        projectId, runId, resultId, parentStepId: step.parentStep?.id ?? null,
        name: step.name, status: step.status, stage: step.stage,
        startTime: step.startTime.toISOString(), endTime: step.endTime.toISOString(),
        statusDetailsJson: step.statusDetails == null ? null : JSON.stringify(step.statusDetails),
        parametersJson: step.parameters == null ? null : JSON.stringify(step.parameters),
        timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      }),
      redirect: "error",
      signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust Allure step write failed after dispatch");
    const value: unknown = await response.json();
    if (!isRecord(value) || value.projectId !== projectId || value.resultId !== resultId
      || typeof value.id !== "string" || !/^[a-f\d]{8}-(?:[a-f\d]{4}-){3}[a-f\d]{12}$/i.test(value.id)) {
      throw new Error("Invalid Rust Allure step write response after dispatch");
    }
    return value.id;
  }

  async createAllureResult(projectId: string, result: TestResult): Promise<void> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/allure-results`, this.baseUrl);
    const response = await this.fetchImpl(url, { method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ projectId, runId: result.testRun.id, id: result.id, uuid: result.uuid, name: result.name, status: result.status,
        startTime: result.startTime.toISOString(), endTime: result.endTime.toISOString(), labelsJson: JSON.stringify(result.labels ?? null),
        parametersJson: result.parameters === undefined || result.parameters === null ? null : JSON.stringify(result.parameters), timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone }), redirect: "error", signal: AbortSignal.timeout(5000) });
    if (!response.ok) throw new Error("Rust Allure result write failed after dispatch");
    const value: unknown = await response.json();
    if (!isRecord(value) || value.projectId !== projectId || value.id !== result.id) throw new Error("Invalid Rust Allure result response after dispatch");
  }

  async finishRun(projectId: string, run: TestRun): Promise<void> {
    if (run.status !== "completed" && run.status !== "failed") throw new Error("Invalid run status");
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/runs/${run.id}/finish`, this.baseUrl);
    const response = await this.fetchImpl(url, { method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ projectId, status: run.status, endTime: run.endTime.toISOString(), timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone }), redirect: "error", signal: AbortSignal.timeout(5000) });
    if (!response.ok) throw new Error("Rust run update failed after dispatch");
    const payload: unknown = await response.json();
    if (!isRecord(payload) || payload.projectId !== projectId || payload.id !== run.id) throw new Error("Invalid Rust run update response after dispatch");
  }

  async createRun(run: TestRun): Promise<number> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(run.projectId)}/runs`, this.baseUrl);
    const response = await this.fetchImpl(url, { method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ projectId: run.projectId, name: run.name, uuid: run.uuid, tags: run.tags, environment: run.environment ?? null, branch: run.branch ?? null, startTime: run.startTime.toISOString(), timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone }),
      redirect: "error", signal: AbortSignal.timeout(5000) });
    if (!response.ok) throw new Error("Rust run creation failed after dispatch");
    const value: unknown = await response.json();
    if (!isRecord(value) || value.projectId !== run.projectId || !Number.isSafeInteger(value.id) || Number(value.id) <= 0) throw new Error("Invalid Rust run creation response after dispatch");
    return value.id as number;
  }

  async composeNotificationMessage(projectId: string, event: "run-broken" | "run-failed" | "run-completion", input: { name: string; status: string; passed: string; total: string; failed: string; broken: string; skipped: string; branch: string | null; environment: string | null }): Promise<{ title: string; message: string } | undefined> {
    try {
      const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/notification-message`, this.baseUrl);
      const response = await this.fetchImpl(url, { method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" }, body: JSON.stringify({ projectId, event, ...input }), redirect: "error", signal: AbortSignal.timeout(500) });
      if (!response.ok) return undefined;
      const result: unknown = await response.json();
      if (!isRecord(result) || result.projectId !== projectId || result.event !== event || typeof result.title !== "string" || typeof result.message !== "string") return undefined;
      return { title: result.title, message: result.message };
    } catch { return undefined; }
  }

  async normalizeAllureScalars(projectId: string, inputs: AllureScalarInput[]): Promise<AllureScalarOutput[] | undefined> {
    if (!inputs.length || inputs.length > 64) return undefined;
    try {
      const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/allure-scalars`, this.baseUrl);
      const response = await this.fetchImpl(url, { method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify({ projectId, inputs }), redirect: "error", signal: AbortSignal.timeout(1000) });
      if (!response.ok) return undefined;
      const result: unknown = await response.json();
      if (!isRecord(result) || result.projectId !== projectId || !Array.isArray(result.items) || result.items.length !== inputs.length) return undefined;
      const pattern = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
      for (const [i, input] of inputs.entries()) {
        const row: unknown = result.items[i];
        const trimmed = typeof input.uuid === "string" ? input.uuid.trim() : "";
        const valid = pattern.test(trimmed);
        const original = !valid && trimmed ? trimmed : undefined;
        if (!isRecord(row) || row.filename !== input.filename || row.uuid !== (valid ? trimmed : input.fallbackUuid) ||
          row.originalUuid !== original || row.name !== (input.name || input.filename.replace("-result.json", "").replace(".json", "")) || row.status !== (input.status || "unknown") ||
          (input.identityContext !== undefined && row.testIdentity !== resolveAllureIdentity(input.identityContext, row.name)) ||
          (input.labelCandidates !== undefined && JSON.stringify(row.labels) !== JSON.stringify(input.syntheticLabels
            ? composeAllureLabels(normalizePreparedAllureLabels(input.labelCandidates), original, input.syntheticLabels.testCaseId)
            : normalizePreparedAllureLabels(input.labelCandidates)))) return undefined;
      }
      return result.items as AllureScalarOutput[];
    } catch { return undefined; }
  }

  async selectNotificationEvent(projectId: string, events: Array<"run-broken" | "run-failed" | "run-completion">, failed: number, broken: number): Promise<"run-broken" | "run-failed" | "run-completion" | null | undefined> {
    if (!Number.isFinite(failed) || !Number.isFinite(broken)) return undefined;
    try {
      const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/notification-event`, this.baseUrl);
      const response = await this.fetchImpl(url, { method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
        body: JSON.stringify({ projectId, events, failed, broken }), redirect: "error", signal: AbortSignal.timeout(500) });
      if (!response.ok) return undefined;
      const result: unknown = await response.json();
      if (!isRecord(result) || result.projectId !== projectId || (result.event !== null && (typeof result.event !== "string" || !events.includes(result.event as typeof events[number])))) return undefined;
      return result.event as typeof events[number] | null;
    } catch { return undefined; }
  }

  async getNotificationRules(projectId: string): Promise<string | null | undefined> {
    try {
      const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/notification-rules`, this.baseUrl);
      const response = await this.fetchImpl(url, { headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(500) });
      if (!response.ok) return undefined;
      const result: unknown = await response.json();
      if (!isRecord(result) || result.projectId !== projectId || (result.value !== null && typeof result.value !== "string")) return undefined;
      return result.value as string | null;
    } catch { return undefined; }
  }

  async setNotificationRules(projectId: string, value: string): Promise<void> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/notification-rules`, this.baseUrl);
    const response = await this.fetchImpl(url, { method: "PUT", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ projectId, value }), redirect: "error", signal: AbortSignal.timeout(5000) });
    if (!response.ok) throw new Error("Rust notification rules write failed after dispatch");
  }

  async createNotificationDelivery(record: Partial<NotificationDelivery>): Promise<void> {
    if (!record.projectId) throw new Error("Notification project is required");
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(record.projectId)}/notification-deliveries`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ ...record, timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone }),
      redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust notification write failed after dispatch");
  }

  async getNotificationHistory(projectId: string, options: { limit: number; status?: string; runId?: string }): Promise<NotificationDelivery[] | undefined> {
    const runId = options.runId ? Number(options.runId) : undefined;
    if (!Number.isSafeInteger(options.limit) || options.limit < 1 || options.limit > 2147483647 ||
      (runId !== undefined && (!Number.isInteger(runId) || runId < -2147483648 || runId > 2147483647))) return undefined;
    try {
      const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/notification-deliveries`, this.baseUrl);
      url.searchParams.set("limit", String(options.limit));
      if (options.status) url.searchParams.set("status", options.status);
      if (runId !== undefined) url.searchParams.set("runId", String(runId));
      const response = await this.fetchImpl(url, { headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(500) });
      if (!response.ok) return undefined;
      const rows: unknown = await response.json();
      if (!Array.isArray(rows) || rows.length > options.limit) return undefined;
      const normalized: Record<string, unknown>[] = [];
      for (const row of rows) {
        if (!isRecord(row) || row.projectId !== projectId ||
          !["id", "projectId", "event", "destinationId", "destinationType", "status", "dedupeKey", "triggeredBy"].every((key) => typeof row[key] === "string") ||
          !Number.isInteger(row.attempt) || !["runId", "responseCode"].every((key) => row[key] === null || Number.isInteger(row[key])) ||
          !["requestPayload", "responseBody", "errorMessage"].every((key) => row[key] === null || typeof row[key] === "string")) return undefined;
        const value = { ...row };
        for (const key of ["createdAt", "deliveredAt"]) {
          if (key === "deliveredAt" && value[key] === null) continue;
          if (typeof value[key] !== "string") return undefined;
          const date = new Date(value[key] as string);
          if (!Number.isFinite(date.getTime())) return undefined;
          value[key] = date.toISOString();
        }
        normalized.push(value);
      }
      return normalized as unknown as NotificationDelivery[];
    } catch { return undefined; }
  }

  async createRerunJob(fields: Partial<TestRerunJob>): Promise<string> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(fields.projectId!)}/reruns`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ ...fields, timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone }),
      redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (!response.ok) throw new Error("Rust rerun creation failed after dispatch");
    const value: unknown = await response.json();
    if (!isRecord(value) || typeof value.id !== "string" || !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(value.id)) throw new Error("Invalid Rust rerun creation response after dispatch");
    return value.id;
  }

  async getRerunJob(projectId: string, jobId: string): Promise<TestRerunJobResponse | undefined> {
    try {
      const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/reruns/${encodeURIComponent(jobId)}`, this.baseUrl);
      const response = await this.fetchImpl(url, { headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(500) });
      if (!response.ok) return undefined;
      return parseRerunJob(await response.json(), projectId, jobId);
    } catch { return undefined; }
  }

  async finalizeRerunDispatch(projectId: string, jobId: string, update: RerunDispatchWrite): Promise<void> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/reruns/${encodeURIComponent(jobId)}/dispatch-result`, this.baseUrl);
    const { status, message, startedAt, completedAt, metadata, updatedAt } = update;
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ status, message, startedAt, completedAt, metadata, updatedAt, timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone }),
      redirect: "error", signal: AbortSignal.timeout(5000),
    });
    if (response.status !== 204) throw new Error("Rust rerun dispatch result write failed");
  }

  async updateRerunStatus(projectId: string, jobId: string, update: UpdateTestRerunJobStatusInput): Promise<TestRerunJobResponse> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/reruns/${encodeURIComponent(jobId)}/status`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({
        ...update,
        childRunId: update.childRunId === undefined ? undefined : String(update.childRunId),
        timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      }),
      redirect: "error",
      signal: AbortSignal.timeout(5000),
    });
    const payload: unknown = await response.json();
    if (!response.ok) {
      const error = isRecord(payload) ? payload.error : undefined;
      if (isRecord(error) && typeof error.message === "string") {
        if (response.status === 404 && error.code === "RERUN_NOT_FOUND") {
          throw new HttpError(404, error.code, error.message);
        }
        if (response.status === 400 && error.code === "RERUN_INVALID_TRANSITION") {
          throw new HttpError(400, error.code, error.message);
        }
      }
      throw new Error("Rust rerun status update failed after dispatch");
    }
    // PostgreSQL accepts uppercase UUIDs and compact UUID input and returns lowercase canonical text.
    const compactId = jobId.replace(/[{}-]/g, "").toLowerCase();
    const canonicalId = compactId.replace(/^([0-9a-f]{8})([0-9a-f]{4})([0-9a-f]{4})([0-9a-f]{4})([0-9a-f]{12})$/, "$1-$2-$3-$4-$5");
    const job = parseRerunJob(payload, projectId, canonicalId);
    if (!job) throw new Error("Invalid Rust rerun status response after dispatch");
    return job;
  }

  async cancelRerunJob(projectId: string, jobId: string, requestedByUserId?: string): Promise<TestRerunJobResponse> {
    const url = new URL(`/internal/v1/projects/${encodeURIComponent(projectId)}/reruns/${encodeURIComponent(jobId)}/cancel`, this.baseUrl);
    const response = await this.fetchImpl(url, {
      method: "POST",
      headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" },
      body: JSON.stringify({ requestedByUserId, timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone }),
      redirect: "error",
      signal: AbortSignal.timeout(5000),
    });
    const payload: unknown = await response.json();
    if (!response.ok) {
      const error = isRecord(payload) ? payload.error : undefined;
      if (isRecord(error) && typeof error.message === "string") {
        if (response.status === 404 && error.code === "RERUN_NOT_FOUND") {
          throw new HttpError(404, error.code, error.message);
        }
        if (response.status === 400 && error.code === "RERUN_INVALID_STATE") {
          throw new HttpError(400, error.code, error.message);
        }
      }
      throw new Error("Rust rerun cancellation failed after dispatch");
    }
    const compactId = jobId.replace(/[{}-]/g, "").toLowerCase();
    const canonicalId = compactId.replace(/^([0-9a-f]{8})([0-9a-f]{4})([0-9a-f]{4})([0-9a-f]{4})([0-9a-f]{12})$/, "$1-$2-$3-$4-$5");
    const job = parseRerunJob(payload, projectId, canonicalId);
    if (!job) throw new Error("Invalid Rust rerun cancellation response after dispatch");
    return job;
  }

  async observeTestCaseId(projectId: string, testCaseId: string, testIdentity: string, testName?: string): Promise<{ status: "claimed" | "conflict"; ownerIdentity: string }> {
    const url = new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-case-ids/observations", this.baseUrl);
    const response = await this.fetchImpl(url, { method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" }, body: JSON.stringify({ testCaseId, testIdentity, testName }), redirect: "error", signal: AbortSignal.timeout(5000) });
    if (!response.ok) throw new Error("Rust observation failed after dispatch");
    const value: unknown = await response.json();
    if (!isRecord(value) || !["claimed", "conflict"].includes(String(value.status)) || typeof value.ownerIdentity !== "string") throw new Error("Invalid Rust observation response after dispatch");
    return value as { status: "claimed" | "conflict"; ownerIdentity: string };
  }

  async reserveTestCaseId(projectId: string, testIdentity: string, testName: string | undefined, reservedBy: string): Promise<TestCaseIdRegistry> {
    const url = new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-case-ids/reservations", this.baseUrl);
    const response = await this.fetchImpl(url, { method: "POST", headers: { Authorization: "Bearer " + this.token, "Content-Type": "application/json" }, body: JSON.stringify({ testIdentity, testName, reservedBy }), redirect: "error", signal: AbortSignal.timeout(5000) });
    if (!response.ok) throw new Error("Rust reservation failed after dispatch");
    const payload: unknown = await response.json();
    if (!isRecord(payload) || payload.projectId !== projectId || payload.reservedBy !== reservedBy || payload.status !== "reserved") throw new Error("Invalid Rust reservation response after dispatch");
    if (typeof payload.id !== "string" || typeof payload.testCaseId !== "string" || !/^\d+$/.test(payload.testCaseId) || payload.testIdentity !== testIdentity.trim() || payload.testName !== (testName ? testName.trim() : null) || payload.conflictCount !== 0 || payload.claimedAt !== null || payload.lastConflictAt !== null || payload.lastConflictingIdentity !== null || payload.lastConflictingName !== null) throw new Error("Invalid Rust reservation fields after dispatch");
    for (const key of ["claimedAt", "lastSeenAt", "lastConflictAt", "createdAt", "updatedAt"]) {
      if (payload[key] === null && ["claimedAt", "lastConflictAt"].includes(key)) continue;
      if (typeof payload[key] !== "string") throw new Error("Invalid Rust reservation date after dispatch");
      const date = new Date(payload[key] as string);
      if (!Number.isFinite(date.getTime())) throw new Error("Invalid Rust reservation date after dispatch");
      payload[key] = date;
    }
    return payload as unknown as TestCaseIdRegistry;
  }

  async getTestCaseIds(projectId: string, status?: TestCaseIdRegistryStatus): Promise<TestCaseIdRegistry[] | undefined> {
    const url = new URL("/internal/v1/projects/" + encodeURIComponent(projectId) + "/test-case-ids", this.baseUrl);
    if (status) url.searchParams.set("status", status);
    try {
      const response = await this.fetchImpl(url, { headers: { Authorization: "Bearer " + this.token }, redirect: "error", signal: AbortSignal.timeout(500) });
      if (!response.ok) return undefined;
      const payload: unknown = await response.json();
      if (!Array.isArray(payload)) return undefined;
      const rows: TestCaseIdRegistry[] = [];
      for (const value of payload) {
        if (!isRecord(value) || value.projectId !== projectId || (status && value.status !== status)) return undefined;
        for (const key of ["id", "projectId", "testCaseId", "testIdentity", "status"]) if (typeof value[key] !== "string") return undefined;
        if (!["reserved", "claimed", "conflicted"].includes(value.status as string) || !Number.isInteger(value.conflictCount)) return undefined;
        for (const key of ["testName", "reservedBy", "lastConflictingIdentity", "lastConflictingName"]) if (value[key] !== null && typeof value[key] !== "string") return undefined;
        const row = { ...value };
        for (const key of ["claimedAt", "lastSeenAt", "lastConflictAt", "createdAt", "updatedAt"]) {
          if (row[key] === null && ["claimedAt", "lastConflictAt"].includes(key)) continue;
          if (typeof row[key] !== "string") return undefined;
          const date = new Date(row[key] as string);
          if (!Number.isFinite(date.getTime())) return undefined;
          row[key] = date;
        }
        rows.push(row as unknown as TestCaseIdRegistry);
      }
      return rows;
    } catch { return undefined; }
  }

  async getBrandingLogoSetting(): Promise<string | null | undefined> {
    const url = new URL("/internal/v1/settings/branding-logo", this.baseUrl);
    try {
      const response = await this.fetchImpl(url, {
        headers: { Authorization: "Bearer " + this.token },
        redirect: "error",
        signal: AbortSignal.timeout(500),
      });
      if (!response.ok) return undefined;
      const payload: unknown = await response.json();
      if (!isRecord(payload) || typeof payload.tooLarge !== "boolean" || payload.tooLarge) return undefined;
      if (payload.value !== null && typeof payload.value !== "string") return undefined;
      return payload.value;
    } catch {
      return undefined;
    }
  }

  async getTestRun(id: number | string, projectId: string): Promise<TestRun | undefined> {
    const numericId = typeof id === "string" ? Number.parseInt(id, 10) : id;
    if (!Number.isFinite(numericId)) return undefined;

    const url = new URL(
      "/internal/v1/projects/" +
        encodeURIComponent(projectId) +
        "/runs/" +
        encodeURIComponent(String(numericId)),
      this.baseUrl,
    );

    try {
      const response = await this.fetchImpl(url, {
        method: "GET",
        headers: { Authorization: "Bearer " + this.token },
        redirect: "error",
        signal: AbortSignal.timeout(500),
      });
      if (!response.ok) return undefined;
      return this.parseRun(await response.json(), projectId, numericId);
    } catch {
      return undefined;
    }
  }

  async getResultsSnapshot(
    projectId: string,
    id: number | string,
  ): Promise<RustRunResultsSnapshot | undefined> {
    const numericId = Number(id);
    if (!Number.isSafeInteger(numericId) || numericId <= 0) return undefined;

    const url = new URL(
      "/internal/v1/projects/" +
        encodeURIComponent(projectId) +
        "/runs/" +
        encodeURIComponent(String(numericId)) +
        "/results-snapshot",
      this.baseUrl,
    );

    try {
      const response = await this.fetchImpl(url, {
        method: "GET",
        headers: { Authorization: "Bearer " + this.token },
        redirect: "error",
        signal: AbortSignal.timeout(500),
      });
      if (!response.ok) return undefined;

      const payload: unknown = await response.json();
      if (!isRecord(payload)) return undefined;
      if (
        String(payload.runId) !== String(numericId) ||
        payload.projectId !== projectId
      ) return undefined;

      const results = normalizeRows(payload.results);
      const steps = normalizeRows(payload.steps);
      const history = normalizeRows(payload.history);
      if (!results || !steps || !history || !Array.isArray(payload.attachments)) {
        return undefined;
      }

      const attachments = payload.attachments;
      if (attachments.some((attachment) => {
        if (!isRecord(attachment)) return true;
        return typeof attachment.id !== "string" ||
          typeof attachment.name !== "string" ||
          typeof attachment.type !== "string" ||
          typeof attachment.source !== "string" ||
          (attachment.stepId !== null && typeof attachment.stepId !== "string");
      })) return undefined;

      if (results.some((result) =>
        typeof result.id !== "string" ||
        typeof result.name !== "string" ||
        typeof result.status !== "string"
      )) return undefined;
      if (steps.some((step) =>
        typeof step.id !== "string" ||
        typeof step.name !== "string"
      )) return undefined;
      if (history.some((item) =>
        typeof item.id !== "string" ||
        typeof item.name !== "string" ||
        typeof item.status !== "string"
      )) return undefined;

      return {
        runId: numericId,
        projectId,
        results,
        steps,
        attachments: attachments as RustRunResultsSnapshot["attachments"],
        history: history as RustRunResultsSnapshot["history"],
      };
    } catch {
      return undefined;
    }
  }

  async getTestRuns(
    projectId: string,
    options: RunListOptions,
  ): Promise<{ items: TestRun[]; total: number; page: number; limit: number } | undefined> {
    const url = new URL(
      "/internal/v1/projects/" + encodeURIComponent(projectId) + "/runs",
      this.baseUrl,
    );
    for (const [key, value] of Object.entries(options)) {
      if (value !== undefined && value !== "") url.searchParams.set(key, String(value));
    }

    try {
      const response = await this.fetchImpl(url, {
        method: "GET",
        headers: { Authorization: "Bearer " + this.token },
        redirect: "error",
        signal: AbortSignal.timeout(500),
      });
      if (!response.ok) return undefined;
      const payload: unknown = await response.json();
      if (!payload || typeof payload !== "object" || Array.isArray(payload)) return undefined;
      const candidate = payload as Record<string, unknown>;
      if (!Array.isArray(candidate.items)) return undefined;
      const items = candidate.items.map((item) => this.parseRun(item, projectId));
      if (items.some((item) => item === undefined)) return undefined;
      const pagePayload = {
        ...candidate,
        items: items.map((item) => ({
          ...item,
          startTime: item?.startTime?.toISOString() ?? null,
          endTime: item?.endTime?.toISOString() ?? null,
        })),
      };
      if (!runsListResponseSchema.safeParse(pagePayload).success) return undefined;
      return {
        items: items as TestRun[],
        total: candidate.total as number,
        page: candidate.page as number,
        limit: candidate.limit as number,
      };
    } catch {
      return undefined;
    }
  }

  private parseRun(payload: unknown, projectId: string, expectedId?: number): TestRun | undefined {
    if (!payload || typeof payload !== "object" || Array.isArray(payload)) return undefined;
    const candidate = payload as Record<string, unknown>;
    const responseProjectId = candidate.projectId ?? null;
    if (
      (responseProjectId !== projectId && !(projectId === "default" && responseProjectId === null)) ||
      (expectedId !== undefined && Number(candidate.id) !== expectedId)
    ) return undefined;
    const startTime = typeof candidate.startTime === "string" ? new Date(candidate.startTime) : null;
    const endTime = typeof candidate.endTime === "string" ? new Date(candidate.endTime) : null;
    if (
      (startTime && !Number.isFinite(startTime.getTime())) ||
      (endTime && !Number.isFinite(endTime.getTime()))
    ) return undefined;
    const parsed = runSchema.safeParse({
      branch: candidate.branch ?? null,
      endTime: endTime?.toISOString() ?? null,
      environment: candidate.environment ?? null,
      id: candidate.id,
      name: candidate.name,
      projectId: candidate.projectId ?? null,
      startTime: startTime?.toISOString() ?? null,
      stats: candidate.stats,
      status: candidate.status,
      tags: Array.isArray(candidate.tags) ? candidate.tags : [],
      uuid: candidate.uuid ?? null,
    });
    if (!parsed.success) return undefined;
    return { ...parsed.data, startTime, endTime } as TestRun;
  }
}
