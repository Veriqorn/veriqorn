import "reflect-metadata";

import { resolve } from "path";
import { existsSync } from "fs";
import { config as loadDotEnv } from "dotenv";
import { DataSource } from "typeorm";
import { parsePrivateOutboundOrigins } from "./outbound";

import type { LoadedBackendExtension } from "./extensions";

import { User } from "./entities/user.entity";
import { Project } from "./entities/project.entity";
import { ProjectMembership } from "./entities/project-membership.entity";
import { TestRun } from "./entities/test-run.entity";
import { TestResult } from "./entities/test-result.entity";
import { TestStep } from "./entities/test-step.entity";
import { TestAttachment } from "./entities/test-attachment.entity";
import { TestStepAttachment } from "./entities/test-step-attachment.entity";
import { TestArtifact } from "./entities/test-artifact.entity";
import { Settings } from "./entities/settings.entity";
import { ApiKey } from "./entities/api-key.entity";
import { NotificationDelivery } from "./entities/notification-delivery.entity";
import { ChatConversation } from "./entities/chat-conversation.entity";
import { ChatMessage } from "./entities/chat-message.entity";
import { TestRerunJob } from "./entities/test-rerun-job.entity";
import { TestRerunJobItem } from "./entities/test-rerun-job-item.entity";
import { TestCaseIdRegistry } from "./entities/test-case-id-registry.entity";

export type AppConfig = {
  port: number;
  databaseUrl: string;
  jwtSecret: string;
  jwtIssuer: string;
  jwtAudience: string;
  corsOrigins: string[];
  cookieDomain?: string;
  secureCookies: boolean;
  trustProxy: boolean;
  workspaceRoot: string;
  importRoot: string;
  localRepositoryRoots: string[];
  outboundAllowedHosts: string[];
  outboundPrivateAllowedOrigins?: string[];
  backendPublicDir: string;
  uploadsDir: string;
  migrationsGlob: string;
  minioEnabled: boolean;
  minioEndpoint: string;
  minioPort: number;
  minioUseSsl: boolean;
  minioAccessKey: string;
  minioSecretKey: string;
  storageEncryptionKey?: string;
  traceTokenSecret: string;
  traceTokenTtlSeconds: number;
  bootstrapEmptyDatabase: boolean;
  bootstrapAdminEmail?: string;
  bootstrapAdminPassword?: string;
  runMigrations: boolean;
  platformVersion: string;
  updateAgentUrl?: string;
  updateAgentToken?: string;
  databaseSsl: boolean;
  extensionsManifestPath?: string;
  extensionsRoot?: string;
  rustRunsUrl?: string;
  rustRunsToken?: string;
  rustWritesEnabled?: boolean;
  rustAllureScalarsEnabled?: boolean;
  rustAllureResultsEnabled?: boolean;
  rustAllureStepsEnabled?: boolean;
  rustAllureAttachmentReferencesEnabled?: boolean;
  rustAllureObjectMetadataEnabled?: boolean;
  rustAllureInlineContentEnabled?: boolean;
  rustAllureResultAttachmentsEnabled?: boolean;
  rustAllureMergeDeleteEnabled?: boolean;
  rustRunResultsEnabled?: boolean;
  rustSettingsBrandingLogoReadEnabled?: boolean;
  rustRunAttachmentReadsEnabled?: boolean;
  rustAiFailureSynthesisEnabled?: boolean;
  rustAiFailureReplyEnabled?: boolean;
  rustAiFailurePromptEnabled?: boolean;
  rustAiIndexChunksEnabled?: boolean;
  rustAiIndexCatalogReadsEnabled?: boolean;
  rustAiIndexCatalogPairReadsEnabled?: boolean;
  rustAiIndexCatalogWritesEnabled?: boolean;
  aiIndexCatalogAtomicPublishEnabled?: boolean;
  aiIndexCatalogSettingsLockEnabled?: boolean;
  rustAiIndexDocFrequencyEnabled?: boolean;
  rustAiIndexPathHintScoreEnabled?: boolean;
  rustAiRetrievalPathHintBoostEnabled?: boolean;
  rustAiRetrievalSymbolHintBoostEnabled?: boolean;
  rustAiIndexJobShadowEnabled?: boolean;
  rustAiIndexJobStoreEnabled?: boolean;
  rustAiIndexJobEnqueueEnabled?: boolean;
  rustAiIndexJobTerminalEnabled?: boolean;
  rustAiIndexTokensEnabled?: boolean;
  rustAiRetrievalScoreEnabled?: boolean;
  rustAiResultReadsEnabled?: boolean;
  rustAiResultWritesEnabled?: boolean;
  rustKbArticleReadsEnabled?: boolean;
  rustKbCategoryReadsEnabled?: boolean;
  rustKbArticleListReadsEnabled?: boolean;
  rustKbStatusReadsEnabled?: boolean;
  rustKbGenerationJobReadsEnabled?: boolean;
  rustCoverageInventoryReadsEnabled?: boolean;
  rustCoverageRecommendationsReadsEnabled?: boolean;
  rustCoverageSummaryEnabled?: boolean;
  rustCoverageBreakdownEnabled?: boolean;
  rustCoverageModuleBreakdownEnabled?: boolean;
  rustCoverageGapsEnabled?: boolean;
  rustCoverageRecommendationWritesEnabled?: boolean;
  rustCoverageInventoryWritesEnabled?: boolean;
  rustCoverageInventoryRebuildEnabled?: boolean;
  rustAuthSessionReadsEnabled?: boolean;
  rustAuthApiKeyReadsEnabled?: boolean;
  rustAuthApiKeyTouchesEnabled?: boolean;
  rustProjectAccessReadsEnabled?: boolean;
  rustProjectMembershipWritesEnabled?: boolean;
  rustProjectListEnabled?: boolean;
  rustProjectCreateEnabled?: boolean;
  rustProjectDetailsWriteEnabled?: boolean;
  rustProjectArchiveWritesEnabled?: boolean;
  rustProjectDefaultWriteEnabled?: boolean;
  rustProjectPermanentDeleteEnabled?: boolean;
  rustChatNativeEnabled?: boolean;
  rustRerunDispatchWritesEnabled?: boolean;
  rustApiKeyWritesEnabled?: boolean;
  rustAccountWritesEnabled?: boolean;
  rustAuthJwtEnabled?: boolean;
  rustAuthJwtIssueEnabled?: boolean;
  rustNotificationMessageEnabled?: boolean;
};

const entities = [
  User,
  Project,
  ProjectMembership,
  TestRun,
  TestResult,
  TestStep,
  TestAttachment,
  TestStepAttachment,
  TestArtifact,
  Settings,
  ApiKey,
  NotificationDelivery,
  ChatConversation,
  ChatMessage,
  TestRerunJob,
  TestRerunJobItem,
  TestCaseIdRegistry,
];

const parseBoolean = (value: string | undefined, defaultValue: boolean): boolean => {
  if (value === undefined) {
    return defaultValue;
  }

  return ["1", "true", "yes", "on"].includes(value.trim().toLowerCase());
};

export const resolveRustNotificationMessageEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiFailurePromptEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiIndexChunksEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiIndexCatalogReadsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiIndexCatalogPairReadsEnabled = (value?: string): boolean => value === "true";
export const resolveRustAiIndexCatalogWritesEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveAiIndexCatalogAtomicPublishEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveAiIndexCatalogSettingsLockEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiIndexDocFrequencyEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiIndexPathHintScoreEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiRetrievalPathHintBoostEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiRetrievalSymbolHintBoostEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiIndexJobShadowEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiIndexJobStoreEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiIndexJobEnqueueEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAiIndexJobTerminalEnabled = (value?: string): boolean => value === "true";
export const resolveRustAllureResultsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAllureStepsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAllureAttachmentReferencesEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAllureObjectMetadataEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAllureInlineContentEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAllureResultAttachmentsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAllureMergeDeleteEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustAllureScalarsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustRunResultsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustSettingsBrandingLogoReadEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustProjectArchiveWritesEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustProjectDefaultWriteEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustProjectPermanentDeleteEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustChatNativeEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustKbArticleReadsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustKbCategoryReadsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustKbArticleListReadsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustKbStatusReadsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustKbGenerationJobReadsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustCoverageInventoryReadsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustCoverageRecommendationsReadsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustCoverageSummaryEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustCoverageBreakdownEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustCoverageModuleBreakdownEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustCoverageGapsEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustCoverageRecommendationWritesEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustCoverageInventoryWritesEnabled = (value?: string): boolean => parseBoolean(value, false);
export const resolveRustCoverageInventoryRebuildEnabled = (value?: string): boolean => parseBoolean(value, false);

const parseNumber = (value: string | undefined, defaultValue: number): number => {
  if (!value) {
    return defaultValue;
  }

  const parsed = Number.parseInt(value, 10);
  return Number.isFinite(parsed) ? parsed : defaultValue;
};

export const validateInstallationIdentityEncryption = (environment: Record<string, string | undefined> = process.env): void => {
  const required = parseBoolean(environment.VERIQORN_REQUIRE_ENCRYPTED_INSTALLATION_IDENTITY, false);
  const rawKey = environment.VERIQORN_INSTALLATION_KEY_ENCRYPTION_KEY?.trim();
  if (required && !rawKey) {
    throw new Error("VERIQORN_INSTALLATION_KEY_ENCRYPTION_KEY is required when VERIQORN_REQUIRE_ENCRYPTED_INSTALLATION_IDENTITY is enabled");
  }
  if (!rawKey) return;
  if (Buffer.from(rawKey, "base64url").length !== 32) {
    throw new Error("VERIQORN_INSTALLATION_KEY_ENCRYPTION_KEY must be a 32-byte base64url value");
  }
};

const assertBootstrapCredentials = (email: string | undefined, password: string | undefined): void => {
  if (Boolean(email) !== Boolean(password)) {
    throw new Error("BACKEND_BOOTSTRAP_ADMIN_EMAIL and BACKEND_BOOTSTRAP_ADMIN_PASSWORD must be provided together");
  }
  if (!email) return;
  if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email)) {
    throw new Error("BACKEND_BOOTSTRAP_ADMIN_EMAIL must be a valid email address");
  }
  const classes = [/[a-z]/, /[A-Z]/, /\d/, /[^A-Za-z0-9]/].filter((pattern) => pattern.test(password ?? "")).length;
  if ((password?.length ?? 0) < 12 || (password?.length ?? 0) > 128 || classes < 3) {
    throw new Error("BACKEND_BOOTSTRAP_ADMIN_PASSWORD must be 12-128 characters and contain at least three character classes");
  }
};

const resolveSecureCookies = (corsOrigins: string[]): boolean => {
  const override = process.env.BACKEND_SECURE_COOKIES?.trim();
  if (override) {
    return parseBoolean(override, true);
  }

  const originCandidates = [
    process.env.FRONTEND_URL?.trim(),
    ...corsOrigins,
  ].filter((origin): origin is string => Boolean(origin));

  if (originCandidates.length === 0) {
    return process.env.NODE_ENV === "production";
  }

  return originCandidates.some((origin) =>
    origin.toLowerCase().startsWith("https://"),
  );
};

export const resolveMigrationsGlob = (
  projectRoot: string,
  explicitDir = process.env.BACKEND_MIGRATIONS_DIR?.trim(),
): string => {
  const candidateDirs = [
    explicitDir ? resolve(projectRoot, explicitDir) : undefined,
    resolve(projectRoot, "migrations"),
  ].filter((candidate): candidate is string => Boolean(candidate));

  const migrationsDir =
    candidateDirs.find((candidate) => existsSync(candidate)) ??
    candidateDirs[0] ??
    resolve(projectRoot, "migrations");

  return resolve(migrationsDir, "*{.ts,.js}");
};

export const resolveRustRunsConfig = (rawUrl?: string, rawToken?: string) => {
  const rustRunsUrl = rawUrl?.trim().replace(/\/+$/, "") || undefined;
  const rustRunsToken = rawToken?.trim() || undefined;
  if (Boolean(rustRunsUrl) !== Boolean(rustRunsToken)) {
    throw new Error("RUST_RUNS_URL and RUST_RUNS_TOKEN must be configured together");
  }
  if (rustRunsUrl) {
    const parsed = new URL(rustRunsUrl);
    if (
      !["http:", "https:"].includes(parsed.protocol) ||
      parsed.username || parsed.password || parsed.search || parsed.hash ||
      parsed.pathname !== "/" || parsed.hostname !== "127.0.0.1"
    ) {
      throw new Error("RUST_RUNS_URL must be a loopback HTTP(S) origin at 127.0.0.1");
    }
    if (rustRunsToken!.length < 32) {
      throw new Error("RUST_RUNS_TOKEN must contain at least 32 characters");
    }
  }
  return { rustRunsUrl, rustRunsToken };
};
export const loadConfig = (): AppConfig => {
  const projectRoot = resolve(import.meta.dir, "..");
  const workspaceRoot = resolve(projectRoot, "..");
  const defaultExtensionsManifestPath = resolve(projectRoot, "extensions", "manifest.json");
  const envFiles = [resolve(projectRoot, ".env")];

  for (const envFile of envFiles) {
    if (existsSync(envFile)) {
      loadDotEnv({ path: envFile, override: false });
    }
  }

  const databaseUrl = process.env.DATABASE_URL?.trim();
  if (!databaseUrl) {
    throw new Error("DATABASE_URL environment variable is required for backend");
  }

  const jwtSecret = process.env.JWT_SECRET?.trim();
  if (!jwtSecret) {
    throw new Error("JWT_SECRET environment variable is required for backend");
  }
  if (process.env.NODE_ENV === "production" && (
    jwtSecret.length < 32 ||
    ["veriqorn-local-jwt-secret", "your-super-secret-jwt-key-here"].includes(jwtSecret)
  )) {
    throw new Error("JWT_SECRET must be a unique value of at least 32 characters in production");
  }

  const traceTokenSecret = process.env.TRACE_TOKEN_SECRET?.trim();
  if (process.env.NODE_ENV === "production" && (!traceTokenSecret || traceTokenSecret === jwtSecret || traceTokenSecret.length < 32)) {
    throw new Error("TRACE_TOKEN_SECRET must be a distinct value of at least 32 characters in production");
  }
  validateInstallationIdentityEncryption();

  const corsOrigins = process.env.CORS_ORIGINS
    ? process.env.CORS_ORIGINS.split(",").map((origin) => origin.trim()).filter(Boolean)
    : ["http://localhost:3000"];
  const bootstrapAdminEmail = process.env.BACKEND_BOOTSTRAP_ADMIN_EMAIL?.trim() || undefined;
  const bootstrapAdminPassword = process.env.BACKEND_BOOTSTRAP_ADMIN_PASSWORD || undefined;
  assertBootstrapCredentials(bootstrapAdminEmail, bootstrapAdminPassword);

  const { rustRunsUrl, rustRunsToken } = resolveRustRunsConfig(
    process.env.RUST_RUNS_URL,
    process.env.RUST_RUNS_TOKEN,
  );
  const rustAiIndexJobEnqueueEnabled = resolveRustAiIndexJobEnqueueEnabled(
    process.env.RUST_AI_INDEX_JOB_ENQUEUE_ENABLED,
  );
  if (rustAiIndexJobEnqueueEnabled && (!rustRunsUrl || !rustRunsToken)) {
    throw new Error("RUST_AI_INDEX_JOB_ENQUEUE_ENABLED requires RUST_RUNS_URL and RUST_RUNS_TOKEN");
  }
  const rustAiIndexJobTerminalEnabled = resolveRustAiIndexJobTerminalEnabled(process.env.RUST_AI_INDEX_JOB_TERMINAL_ENABLED);
  if (rustAiIndexJobTerminalEnabled && (!rustRunsUrl || !rustRunsToken)) {
    throw new Error("RUST_AI_INDEX_JOB_TERMINAL_ENABLED requires RUST_RUNS_URL and RUST_RUNS_TOKEN");
  }
  const rustAiIndexCatalogPairReadsEnabled = resolveRustAiIndexCatalogPairReadsEnabled(process.env.RUST_AI_INDEX_CATALOG_PAIR_READ_ENABLED);
  if (rustAiIndexCatalogPairReadsEnabled && (!rustRunsUrl || !rustRunsToken)) {
    throw new Error("RUST_AI_INDEX_CATALOG_PAIR_READ_ENABLED requires RUST_RUNS_URL and RUST_RUNS_TOKEN");
  }
  return {
    port: parseNumber(process.env.PORT, 3001),
    databaseUrl,
    jwtSecret,
    jwtIssuer: process.env.JWT_ISSUER?.trim() || "veriqorn-platform",
    jwtAudience: process.env.JWT_AUDIENCE?.trim() || "veriqorn-api",
    corsOrigins,
    cookieDomain: process.env.COOKIE_DOMAIN?.trim() || undefined,
    secureCookies: resolveSecureCookies(corsOrigins),
    trustProxy: parseBoolean(process.env.BACKEND_TRUST_PROXY, false),
    workspaceRoot,
    importRoot: resolve(workspaceRoot, process.env.ALLURE_IMPORT_ROOT?.trim() || "backend/uploads"),
    localRepositoryRoots: (process.env.LOCAL_REPOSITORY_ROOTS?.split(",") ?? ["backend/src", "frontend/src", "packages/contracts/src", "kb-site/src", "test"])
      .map((entry) => resolve(workspaceRoot, entry.trim()))
      .filter(Boolean),
    outboundAllowedHosts: (process.env.OUTBOUND_ALLOWED_HOSTS?.split(",") ?? []).map((entry) => entry.trim().toLowerCase()).filter(Boolean),
    outboundPrivateAllowedOrigins: parsePrivateOutboundOrigins(process.env.OUTBOUND_PRIVATE_ALLOWED_ORIGINS),
    backendPublicDir: resolve(projectRoot, "public"),
    uploadsDir: resolve(projectRoot, "uploads"),
    migrationsGlob: resolveMigrationsGlob(projectRoot),
    minioEnabled: parseBoolean(process.env.MINIO_ENABLED, true),
    minioEndpoint: process.env.MINIO_ENDPOINT?.trim() || "localhost",
    minioPort: parseNumber(process.env.MINIO_PORT, 9000),
    minioUseSsl: parseBoolean(process.env.MINIO_USE_SSL, false),
    minioAccessKey: process.env.MINIO_ACCESS_KEY?.trim() || "",
    minioSecretKey: process.env.MINIO_SECRET_KEY?.trim() || "",
    storageEncryptionKey: process.env.VERIQORN_STORAGE_ENCRYPTION_KEY?.trim() || undefined,
    traceTokenSecret: traceTokenSecret || jwtSecret,
    traceTokenTtlSeconds: parseNumber(process.env.TRACE_TOKEN_TTL_SECONDS, 300),
    bootstrapEmptyDatabase: parseBoolean(
      process.env.BACKEND_BOOTSTRAP_EMPTY_DATABASE,
      true,
    ),
    bootstrapAdminEmail,
    bootstrapAdminPassword,
    runMigrations: parseBoolean(process.env.BACKEND_RUN_MIGRATIONS, false),
    platformVersion: process.env.PLATFORM_VERSION?.trim() || "dev",
    updateAgentUrl: process.env.PLATFORM_UPDATE_AGENT_URL?.trim().replace(/\/+$/, "") || undefined,
    updateAgentToken: process.env.PLATFORM_UPDATE_AGENT_TOKEN?.trim() || undefined,
    databaseSsl: parseBoolean(process.env.DATABASE_SSL, false),
    ...(rustRunsUrl && rustRunsToken ? { rustRunsUrl, rustRunsToken } : {}),
    rustWritesEnabled: parseBoolean(process.env.RUST_WRITES_ENABLED, false),
    rustAllureScalarsEnabled: resolveRustAllureScalarsEnabled(process.env.RUST_ALLURE_SCALARS_ENABLED),
    rustAllureResultsEnabled: resolveRustAllureResultsEnabled(process.env.RUST_ALLURE_RESULTS_ENABLED),
    rustAllureStepsEnabled: resolveRustAllureStepsEnabled(process.env.RUST_ALLURE_STEPS_ENABLED),
    rustAllureAttachmentReferencesEnabled: resolveRustAllureAttachmentReferencesEnabled(process.env.RUST_ALLURE_ATTACHMENT_REFERENCES_ENABLED),
    rustAllureObjectMetadataEnabled: resolveRustAllureObjectMetadataEnabled(process.env.RUST_ALLURE_OBJECT_METADATA_ENABLED),
    rustAllureInlineContentEnabled: resolveRustAllureInlineContentEnabled(process.env.RUST_ALLURE_INLINE_CONTENT_ENABLED),
    rustAllureResultAttachmentsEnabled: resolveRustAllureResultAttachmentsEnabled(process.env.RUST_ALLURE_RESULT_ATTACHMENTS_ENABLED),
    rustAllureMergeDeleteEnabled: resolveRustAllureMergeDeleteEnabled(process.env.RUST_ALLURE_MERGE_DELETE_ENABLED),
    rustRunResultsEnabled: resolveRustRunResultsEnabled(process.env.RUST_RUN_RESULTS_ENABLED),
    rustSettingsBrandingLogoReadEnabled: resolveRustSettingsBrandingLogoReadEnabled(process.env.RUST_SETTINGS_BRANDING_LOGO_READ_ENABLED),
    rustRunAttachmentReadsEnabled: parseBoolean(process.env.RUST_RUN_ATTACHMENT_READS_ENABLED, false),
    rustAiFailureSynthesisEnabled: parseBoolean(process.env.RUST_AI_FAILURE_SYNTHESIS_ENABLED, false),
    rustAiFailureReplyEnabled: parseBoolean(process.env.RUST_AI_FAILURE_REPLY_ENABLED, false),
    rustAiFailurePromptEnabled: resolveRustAiFailurePromptEnabled(process.env.RUST_AI_FAILURE_PROMPT_ENABLED),
    rustAiIndexChunksEnabled: resolveRustAiIndexChunksEnabled(process.env.RUST_AI_INDEX_CHUNKS_ENABLED),
    rustAiIndexCatalogReadsEnabled: resolveRustAiIndexCatalogReadsEnabled(process.env.RUST_AI_INDEX_CATALOG_READS_ENABLED),
    rustAiIndexCatalogPairReadsEnabled,
    rustAiIndexCatalogWritesEnabled: resolveRustAiIndexCatalogWritesEnabled(process.env.RUST_AI_INDEX_CATALOG_WRITES_ENABLED),
    aiIndexCatalogAtomicPublishEnabled: resolveAiIndexCatalogAtomicPublishEnabled(process.env.AI_INDEX_CATALOG_ATOMIC_PUBLISH_ENABLED),
    aiIndexCatalogSettingsLockEnabled: resolveAiIndexCatalogSettingsLockEnabled(process.env.AI_INDEX_CATALOG_SETTINGS_LOCK_ENABLED),
    rustAiIndexDocFrequencyEnabled: resolveRustAiIndexDocFrequencyEnabled(process.env.RUST_AI_INDEX_DOC_FREQUENCY_ENABLED),
    rustAiIndexPathHintScoreEnabled: resolveRustAiIndexPathHintScoreEnabled(process.env.RUST_AI_INDEX_PATH_HINT_SCORE_ENABLED),
    rustAiRetrievalPathHintBoostEnabled: resolveRustAiRetrievalPathHintBoostEnabled(process.env.RUST_AI_RETRIEVAL_PATH_HINT_BOOST_ENABLED),
    rustAiRetrievalSymbolHintBoostEnabled: resolveRustAiRetrievalSymbolHintBoostEnabled(process.env.RUST_AI_RETRIEVAL_SYMBOL_HINT_BOOST_ENABLED),
    rustAiIndexJobShadowEnabled: resolveRustAiIndexJobShadowEnabled(process.env.RUST_AI_INDEX_JOB_SHADOW_ENABLED),
    rustAiIndexJobStoreEnabled: resolveRustAiIndexJobStoreEnabled(process.env.RUST_AI_INDEX_JOB_STORE_ENABLED),
    rustAiIndexJobEnqueueEnabled,
    rustAiIndexJobTerminalEnabled,
    rustAiIndexTokensEnabled: parseBoolean(process.env.RUST_AI_INDEX_TOKENS_ENABLED, false),
    rustAiRetrievalScoreEnabled: parseBoolean(process.env.RUST_AI_RETRIEVAL_SCORE_ENABLED, false),
    rustAiResultReadsEnabled: parseBoolean(process.env.RUST_AI_RESULT_READS_ENABLED, false),
    rustAiResultWritesEnabled: parseBoolean(process.env.RUST_AI_RESULT_WRITES_ENABLED, false),
    rustKbArticleReadsEnabled: resolveRustKbArticleReadsEnabled(process.env.RUST_KB_ARTICLE_READS_ENABLED),
    rustKbCategoryReadsEnabled: resolveRustKbCategoryReadsEnabled(process.env.RUST_KB_CATEGORY_READS_ENABLED),
    rustKbArticleListReadsEnabled: resolveRustKbArticleListReadsEnabled(process.env.RUST_KB_ARTICLE_LIST_READS_ENABLED),
    rustKbStatusReadsEnabled: resolveRustKbStatusReadsEnabled(process.env.RUST_KB_STATUS_READS_ENABLED),
    rustKbGenerationJobReadsEnabled: resolveRustKbGenerationJobReadsEnabled(process.env.RUST_KB_GENERATION_JOB_READS_ENABLED),
    rustCoverageInventoryReadsEnabled: resolveRustCoverageInventoryReadsEnabled(process.env.RUST_COVERAGE_INVENTORY_READS_ENABLED),
    rustCoverageRecommendationsReadsEnabled: resolveRustCoverageRecommendationsReadsEnabled(process.env.RUST_COVERAGE_RECOMMENDATIONS_READS_ENABLED),
    rustCoverageSummaryEnabled: resolveRustCoverageSummaryEnabled(process.env.RUST_COVERAGE_SUMMARY_ENABLED),
    rustCoverageBreakdownEnabled: resolveRustCoverageBreakdownEnabled(process.env.RUST_COVERAGE_BREAKDOWN_ENABLED),
    rustCoverageModuleBreakdownEnabled: resolveRustCoverageModuleBreakdownEnabled(process.env.RUST_COVERAGE_MODULE_BREAKDOWN_ENABLED),
    rustCoverageGapsEnabled: resolveRustCoverageGapsEnabled(process.env.RUST_COVERAGE_GAPS_ENABLED),
    rustCoverageRecommendationWritesEnabled: resolveRustCoverageRecommendationWritesEnabled(process.env.RUST_COVERAGE_RECOMMENDATION_WRITES_ENABLED),
    rustCoverageInventoryWritesEnabled: resolveRustCoverageInventoryWritesEnabled(process.env.RUST_COVERAGE_INVENTORY_WRITES_ENABLED),
    rustCoverageInventoryRebuildEnabled: resolveRustCoverageInventoryRebuildEnabled(process.env.RUST_COVERAGE_INVENTORY_REBUILD_ENABLED),
    rustAuthSessionReadsEnabled: parseBoolean(process.env.RUST_AUTH_SESSION_READS_ENABLED, false),
    rustAuthApiKeyReadsEnabled: parseBoolean(process.env.RUST_AUTH_API_KEY_READS_ENABLED, false),
    rustAuthApiKeyTouchesEnabled: parseBoolean(process.env.RUST_AUTH_API_KEY_TOUCHES_ENABLED, false),
    rustProjectAccessReadsEnabled: parseBoolean(process.env.RUST_PROJECT_ACCESS_READS_ENABLED, false),
    rustProjectMembershipWritesEnabled: parseBoolean(process.env.RUST_PROJECT_MEMBERSHIP_WRITES_ENABLED, false),
    rustProjectListEnabled: parseBoolean(process.env.RUST_PROJECT_LIST_ENABLED, false),
    rustProjectCreateEnabled: parseBoolean(process.env.RUST_PROJECT_CREATE_ENABLED, false),
    rustProjectDetailsWriteEnabled: parseBoolean(process.env.RUST_PROJECT_DETAILS_WRITE_ENABLED, false),
    rustProjectArchiveWritesEnabled: resolveRustProjectArchiveWritesEnabled(process.env.RUST_PROJECT_ARCHIVE_WRITES_ENABLED),
    rustProjectDefaultWriteEnabled: resolveRustProjectDefaultWriteEnabled(process.env.RUST_PROJECT_DEFAULT_WRITE_ENABLED),
    rustProjectPermanentDeleteEnabled: resolveRustProjectPermanentDeleteEnabled(process.env.RUST_PROJECT_PERMANENT_DELETE_ENABLED),
    rustChatNativeEnabled: resolveRustChatNativeEnabled(process.env.RUST_CHAT_NATIVE_ENABLED),
    rustRerunDispatchWritesEnabled: parseBoolean(process.env.RUST_RERUN_DISPATCH_WRITES_ENABLED, false),
    rustApiKeyWritesEnabled: parseBoolean(process.env.RUST_API_KEY_WRITES_ENABLED, false),
    rustAccountWritesEnabled: parseBoolean(process.env.RUST_ACCOUNT_WRITES_ENABLED, false),
    rustAuthJwtEnabled: parseBoolean(process.env.RUST_AUTH_JWT_ENABLED, false),
    rustAuthJwtIssueEnabled: parseBoolean(process.env.RUST_AUTH_JWT_ISSUE_ENABLED, false),
    rustNotificationMessageEnabled: resolveRustNotificationMessageEnabled(process.env.RUST_NOTIFICATION_MESSAGE_ENABLED),
    extensionsManifestPath: process.env.VERIQORN_EXTENSIONS_MANIFEST?.trim()
      ? resolve(projectRoot, process.env.VERIQORN_EXTENSIONS_MANIFEST.trim())
      : existsSync(defaultExtensionsManifestPath)
        ? defaultExtensionsManifestPath
        : undefined,
    extensionsRoot: resolve(projectRoot, process.env.VERIQORN_EXTENSIONS_ROOT?.trim() || "extensions"),
  };
};

export const createDataSource = (
  config: AppConfig,
  extensions: ReadonlyArray<Pick<LoadedBackendExtension, "entities" | "migrations">> = [],
): DataSource => {
  const extensionEntities = extensions.flatMap((extension) => extension.entities ?? []);
  const extensionMigrations = extensions.flatMap((extension) => extension.migrations ?? []);
  return new DataSource({
    type: "postgres",
    url: config.databaseUrl,
    // Extension descriptors are validated by the explicit manifest loader
    // before reaching this composition point. TypeORM accepts entity targets
    // and migration classes at runtime; the public SDK intentionally keeps
    // these framework-specific values opaque.
    entities: [...entities, ...extensionEntities] as never,
    synchronize: false,
    migrations: [config.migrationsGlob, ...extensionMigrations] as never,
    extra: {
      client_encoding: "utf8",
    },
    ssl: config.databaseSsl ? { rejectUnauthorized: parseBoolean(process.env.DATABASE_SSL_REJECT_UNAUTHORIZED, true) } : false,
  });
};
