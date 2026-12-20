import { mkdtempSync, mkdirSync, rmSync } from "fs";
import { tmpdir } from "os";
import { join, resolve } from "path";

import { afterEach, describe, expect, it } from "bun:test";

import { createDataSource, resolveMigrationsGlob, resolveRustRunsConfig, resolveRustAllureScalarsEnabled, resolveRustAllureResultsEnabled, resolveRustAllureStepsEnabled, resolveRustAllureAttachmentReferencesEnabled, resolveRustAllureObjectMetadataEnabled, resolveRustAllureInlineContentEnabled, resolveRustNotificationMessageEnabled, resolveRustRunResultsEnabled, resolveRustProjectArchiveWritesEnabled, resolveRustProjectDefaultWriteEnabled, resolveRustProjectPermanentDeleteEnabled, resolveRustChatNativeEnabled, resolveRustKbArticleReadsEnabled, resolveRustKbCategoryReadsEnabled, resolveRustKbArticleListReadsEnabled, resolveRustKbStatusReadsEnabled, resolveRustCoverageInventoryReadsEnabled, resolveRustCoverageRecommendationsReadsEnabled, resolveRustCoverageSummaryEnabled, resolveRustCoverageBreakdownEnabled, resolveRustCoverageModuleBreakdownEnabled, resolveRustCoverageGapsEnabled, resolveRustCoverageRecommendationWritesEnabled, resolveRustCoverageInventoryWritesEnabled, resolveRustCoverageInventoryRebuildEnabled, resolveRustKbGenerationJobReadsEnabled, resolveAiIndexCatalogAtomicPublishEnabled, resolveAiIndexCatalogSettingsLockEnabled, validateInstallationIdentityEncryption } from "../src/config";
import { createTestConfig } from "./test-helpers";

const tempRoots: string[] = [];

afterEach(() => {
  for (const root of tempRoots.splice(0)) {
    rmSync(root, { force: true, recursive: true });
  }
});

describe("AI index catalog atomic publish gate", () => {
  it("is opt-in and accepts an explicit true value", () => {
    expect(resolveAiIndexCatalogAtomicPublishEnabled()).toBe(false);
    expect(resolveAiIndexCatalogAtomicPublishEnabled("false")).toBe(false);
    expect(resolveAiIndexCatalogAtomicPublishEnabled("true")).toBe(true);
  });
  it("keeps the compatibility writer lock separately opt-in", () => {
    expect(resolveAiIndexCatalogSettingsLockEnabled()).toBe(false);
    expect(resolveAiIndexCatalogSettingsLockEnabled("false")).toBe(false);
    expect(resolveAiIndexCatalogSettingsLockEnabled("true")).toBe(true);
  });
});
const createTempRoots = () => {
  const root = mkdtempSync(join(tmpdir(), "backend-config-"));
  tempRoots.push(root);

  return {
    projectRoot: join(root, "backend"),
  };
};

describe("resolveMigrationsGlob", () => {
  it("uses packaged backend migrations when they exist", () => {
    const { projectRoot } = createTempRoots();
    mkdirSync(join(projectRoot, "migrations"), { recursive: true });

    const migrationsGlob = resolveMigrationsGlob(projectRoot);

    expect(migrationsGlob).toBe(
      resolve(projectRoot, "migrations", "*{.ts,.js}"),
    );
  });

  it("defaults to packaged backend migrations even before the directory exists", () => {
    const { projectRoot } = createTempRoots();

    const migrationsGlob = resolveMigrationsGlob(projectRoot);

    expect(migrationsGlob).toBe(
      resolve(projectRoot, "migrations", "*{.ts,.js}"),
    );
  });

  it("honors an explicit override when present", () => {
    const { projectRoot } = createTempRoots();
    mkdirSync(join(projectRoot, "custom-migrations"), { recursive: true });

    const migrationsGlob = resolveMigrationsGlob(
      projectRoot,
      "custom-migrations",
    );

    expect(migrationsGlob).toBe(
      resolve(projectRoot, "custom-migrations", "*{.ts,.js}"),
    );
  });
});

describe("installation identity encryption configuration", () => {
  it("requires a master key only when the deployment policy enables it", () => {
    expect(() => validateInstallationIdentityEncryption({
      VERIQORN_REQUIRE_ENCRYPTED_INSTALLATION_IDENTITY: "true",
    })).toThrow("VERIQORN_INSTALLATION_KEY_ENCRYPTION_KEY is required");
    expect(() => validateInstallationIdentityEncryption({})).not.toThrow();
  });

  it("rejects malformed configured master keys before startup", () => {
    expect(() => validateInstallationIdentityEncryption({
      VERIQORN_INSTALLATION_KEY_ENCRYPTION_KEY: "too-short",
    })).toThrow("32-byte base64url");
  });
});

describe("Rust sidecar configuration", () => {
  it("keeps coherent AI catalog pair reads strictly opt-in", async () => {
    const { resolveRustAiIndexCatalogPairReadsEnabled } = await import("../src/config");
    expect(resolveRustAiIndexCatalogPairReadsEnabled()).toBe(false);
    expect(resolveRustAiIndexCatalogPairReadsEnabled("false")).toBe(false);
    expect(resolveRustAiIndexCatalogPairReadsEnabled("TRUE")).toBe(false);
    expect(resolveRustAiIndexCatalogPairReadsEnabled("true")).toBe(true);
  });

  it("keeps branding logo reads behind an opt-in flag", async () => {
    const { resolveRustSettingsBrandingLogoReadEnabled } = await import("../src/config");
    expect(resolveRustSettingsBrandingLogoReadEnabled()).toBe(false);
    expect(resolveRustSettingsBrandingLogoReadEnabled("false")).toBe(false);
    expect(resolveRustSettingsBrandingLogoReadEnabled("true")).toBe(true);
  });
  it("keeps AI index chunking opt-in", async () => {
    const { resolveRustAiIndexChunksEnabled } = await import("../src/config");
    expect(resolveRustAiIndexChunksEnabled()).toBe(false);
    expect(resolveRustAiIndexChunksEnabled("false")).toBe(false);
    expect(resolveRustAiIndexChunksEnabled("true")).toBe(true);
  });
  it("keeps AI index catalog writes behind the separate opt-in flag", async () => {
    const { resolveRustAiIndexCatalogWritesEnabled } = await import("../src/config");
    expect(resolveRustAiIndexCatalogWritesEnabled()).toBe(false);
    expect(resolveRustAiIndexCatalogWritesEnabled("false")).toBe(false);
    expect(resolveRustAiIndexCatalogWritesEnabled("true")).toBe(true);
  });
  it("keeps AI index catalog reads behind an opt-in flag", async () => {
    const { resolveRustAiIndexCatalogReadsEnabled } = await import("../src/config");
    expect(resolveRustAiIndexCatalogReadsEnabled()).toBe(false);
    expect(resolveRustAiIndexCatalogReadsEnabled("false")).toBe(false);
    expect(resolveRustAiIndexCatalogReadsEnabled("true")).toBe(true);
  });
  it("keeps AI index document frequency behind an opt-in flag", async () => {
    const { resolveRustAiIndexDocFrequencyEnabled } = await import("../src/config");
    expect(resolveRustAiIndexDocFrequencyEnabled()).toBe(false);
    expect(resolveRustAiIndexDocFrequencyEnabled("false")).toBe(false);
    expect(resolveRustAiIndexDocFrequencyEnabled("true")).toBe(true);
  });
  it("keeps AI index path-hint scoring behind an opt-in flag", async () => {
    const { resolveRustAiIndexPathHintScoreEnabled } = await import("../src/config");
    expect(resolveRustAiIndexPathHintScoreEnabled()).toBe(false);
    expect(resolveRustAiIndexPathHintScoreEnabled("false")).toBe(false);
    expect(resolveRustAiIndexPathHintScoreEnabled("true")).toBe(true);
  });
  it("keeps legacy retrieval path-hint boosts behind an opt-in flag", async () => {
    const { resolveRustAiRetrievalPathHintBoostEnabled } = await import("../src/config");
    expect(resolveRustAiRetrievalPathHintBoostEnabled()).toBe(false);
    expect(resolveRustAiRetrievalPathHintBoostEnabled("false")).toBe(false);
    expect(resolveRustAiRetrievalPathHintBoostEnabled("true")).toBe(true);
  });
  it("keeps legacy retrieval symbol-hint boosts behind an opt-in flag", async () => {
    const { resolveRustAiRetrievalSymbolHintBoostEnabled } = await import("../src/config");
    expect(resolveRustAiRetrievalSymbolHintBoostEnabled()).toBe(false);
    expect(resolveRustAiRetrievalSymbolHintBoostEnabled("false")).toBe(false);
    expect(resolveRustAiRetrievalSymbolHintBoostEnabled("true")).toBe(true);
  });
  it("keeps Rust index-job shadow verification opt-in", async () => {
    const { resolveRustAiIndexJobShadowEnabled } = await import("../src/config");
    expect(resolveRustAiIndexJobShadowEnabled()).toBe(false);
    expect(resolveRustAiIndexJobShadowEnabled("false")).toBe(false);
    expect(resolveRustAiIndexJobShadowEnabled("true")).toBe(true);
  });
  it("keeps Rust index-job state persistence opt-in", async () => {
    const { resolveRustAiIndexJobStoreEnabled } = await import("../src/config");
    expect(resolveRustAiIndexJobStoreEnabled()).toBe(false);
    expect(resolveRustAiIndexJobStoreEnabled("false")).toBe(false);
    expect(resolveRustAiIndexJobStoreEnabled("true")).toBe(true);
  });
  it("keeps durable AI index-job enqueue opt-in", async () => {
    const { resolveRustAiIndexJobEnqueueEnabled } = await import("../src/config");
    expect(resolveRustAiIndexJobEnqueueEnabled()).toBe(false);
    expect(resolveRustAiIndexJobEnqueueEnabled("false")).toBe(false);
    expect(resolveRustAiIndexJobEnqueueEnabled("true")).toBe(true);
  });
  it("keeps index-job terminal requests strictly opt-in", async () => {
    const { resolveRustAiIndexJobTerminalEnabled } = await import("../src/config");
    expect(resolveRustAiIndexJobTerminalEnabled()).toBe(false);
    expect(resolveRustAiIndexJobTerminalEnabled("TRUE")).toBe(false);
    expect(resolveRustAiIndexJobTerminalEnabled("1")).toBe(false);
    expect(resolveRustAiIndexJobTerminalEnabled("true")).toBe(true);
  });
  it("keeps failure prompt port opt-in", async () => {
    const { resolveRustAiFailurePromptEnabled } = await import("../src/config");
    expect(resolveRustAiFailurePromptEnabled()).toBe(false);
    expect(resolveRustAiFailurePromptEnabled("false")).toBe(false);
    expect(resolveRustAiFailurePromptEnabled("true")).toBe(true);
  });
  it("keeps notification message processing opt-in", () => {
    expect(resolveRustNotificationMessageEnabled()).toBe(false);
    expect(resolveRustNotificationMessageEnabled("false")).toBe(false);
    expect(resolveRustNotificationMessageEnabled("true")).toBe(true);
  });
  it("keeps Allure result writes opt-in", () => {
    expect(resolveRustAllureResultsEnabled()).toBe(false);
    expect(resolveRustAllureResultsEnabled("true")).toBe(true);
  });
  it("keeps Allure step writes opt-in", () => {
    expect(resolveRustAllureStepsEnabled()).toBe(false);
    expect(resolveRustAllureStepsEnabled("false")).toBe(false);
    expect(resolveRustAllureStepsEnabled("true")).toBe(true);
  });
  it("keeps Allure attachment reference writes opt-in", () => {
    expect(resolveRustAllureAttachmentReferencesEnabled()).toBe(false);
    expect(resolveRustAllureAttachmentReferencesEnabled("false")).toBe(false);
    expect(resolveRustAllureAttachmentReferencesEnabled("true")).toBe(true);
  });
  it("keeps Allure object metadata updates opt-in", () => {
    expect(resolveRustAllureObjectMetadataEnabled()).toBe(false);
    expect(resolveRustAllureObjectMetadataEnabled("false")).toBe(false);
    expect(resolveRustAllureObjectMetadataEnabled("true")).toBe(true);
  });
  it("keeps Allure inline content writes opt-in", () => {
    expect(resolveRustAllureInlineContentEnabled()).toBe(false);
    expect(resolveRustAllureInlineContentEnabled("false")).toBe(false);
    expect(resolveRustAllureInlineContentEnabled("true")).toBe(true);
  });
  it("keeps Allure scalar processing opt-in", () => {
    expect(resolveRustAllureScalarsEnabled()).toBe(false);
    expect(resolveRustAllureScalarsEnabled("false")).toBe(false);
    expect(resolveRustAllureScalarsEnabled("true")).toBe(true);
    expect(resolveRustAllureScalarsEnabled("1")).toBe(true);
  });
  it("keeps Rust public run-result reads opt-in", () => {
    expect(resolveRustRunResultsEnabled()).toBe(false);
    expect(resolveRustRunResultsEnabled("false")).toBe(false);
    expect(resolveRustRunResultsEnabled("true")).toBe(true);
  });
  it("keeps Rust project archive writes opt-in", () => {
    expect(resolveRustProjectArchiveWritesEnabled()).toBe(false);
    expect(resolveRustProjectArchiveWritesEnabled("false")).toBe(false);
    expect(resolveRustProjectArchiveWritesEnabled("true")).toBe(true);
  });
  it("keeps Rust project default changes opt-in", () => {
    expect(resolveRustProjectDefaultWriteEnabled()).toBe(false);
    expect(resolveRustProjectDefaultWriteEnabled("false")).toBe(false);
    expect(resolveRustProjectDefaultWriteEnabled("true")).toBe(true);
  });
  it("keeps Rust permanent project deletion opt-in", () => {
    expect(resolveRustProjectPermanentDeleteEnabled()).toBe(false);
    expect(resolveRustProjectPermanentDeleteEnabled("false")).toBe(false);
    expect(resolveRustProjectPermanentDeleteEnabled("true")).toBe(true);
  });
  it("keeps native Rust chat storage opt-in", () => {
    expect(resolveRustChatNativeEnabled()).toBe(false);
    expect(resolveRustChatNativeEnabled("false")).toBe(false);
    expect(resolveRustChatNativeEnabled("true")).toBe(true);
  });
  it("keeps Rust KB article reads opt-in", () => {
    expect(resolveRustKbArticleReadsEnabled()).toBe(false);
    expect(resolveRustKbArticleReadsEnabled("false")).toBe(false);
    expect(resolveRustKbArticleReadsEnabled("true")).toBe(true);
  });
  it("keeps Rust KB category reads opt-in", () => {
    expect(resolveRustKbCategoryReadsEnabled()).toBe(false);
    expect(resolveRustKbCategoryReadsEnabled("false")).toBe(false);
    expect(resolveRustKbCategoryReadsEnabled("true")).toBe(true);
  });
  it("keeps Rust KB article-list reads opt-in", () => {
    expect(resolveRustKbArticleListReadsEnabled()).toBe(false);
    expect(resolveRustKbArticleListReadsEnabled("false")).toBe(false);
    expect(resolveRustKbArticleListReadsEnabled("true")).toBe(true);
  });
  it("keeps Rust KB status reads opt-in", () => {
    expect(resolveRustKbStatusReadsEnabled()).toBe(false);
    expect(resolveRustKbStatusReadsEnabled("false")).toBe(false);
    expect(resolveRustKbStatusReadsEnabled("true")).toBe(true);
  });
  it("keeps Rust KB generation job reads opt-in", () => {
    expect(resolveRustKbGenerationJobReadsEnabled()).toBe(false);
    expect(resolveRustKbGenerationJobReadsEnabled("false")).toBe(false);
    expect(resolveRustKbGenerationJobReadsEnabled("true")).toBe(true);
  });
  it("keeps Rust Enterprise coverage reads opt-in", () => {
    expect(resolveRustCoverageRecommendationsReadsEnabled()).toBe(false);
    expect(resolveRustCoverageRecommendationsReadsEnabled("false")).toBe(false);
    expect(resolveRustCoverageRecommendationsReadsEnabled("true")).toBe(true);
    expect(resolveRustCoverageInventoryReadsEnabled()).toBe(false);
    expect(resolveRustCoverageInventoryReadsEnabled("false")).toBe(false);
    expect(resolveRustCoverageInventoryReadsEnabled("true")).toBe(true);
    expect(resolveRustCoverageSummaryEnabled()).toBe(false);
    expect(resolveRustCoverageSummaryEnabled("false")).toBe(false);
    expect(resolveRustCoverageSummaryEnabled("true")).toBe(true);
    expect(resolveRustCoverageBreakdownEnabled()).toBe(false);
    expect(resolveRustCoverageBreakdownEnabled("false")).toBe(false);
    expect(resolveRustCoverageBreakdownEnabled("true")).toBe(true);
    expect(resolveRustCoverageModuleBreakdownEnabled()).toBe(false);
    expect(resolveRustCoverageModuleBreakdownEnabled("false")).toBe(false);
    expect(resolveRustCoverageModuleBreakdownEnabled("true")).toBe(true);
    expect(resolveRustCoverageGapsEnabled()).toBe(false);
    expect(resolveRustCoverageGapsEnabled("false")).toBe(false);
    expect(resolveRustCoverageGapsEnabled("true")).toBe(true);
    expect(resolveRustCoverageRecommendationWritesEnabled()).toBe(false);
    expect(resolveRustCoverageRecommendationWritesEnabled("false")).toBe(false);
    expect(resolveRustCoverageRecommendationWritesEnabled("true")).toBe(true);
    expect(resolveRustCoverageInventoryWritesEnabled()).toBe(false);
    expect(resolveRustCoverageInventoryWritesEnabled("false")).toBe(false);
    expect(resolveRustCoverageInventoryWritesEnabled("true")).toBe(true);
    expect(resolveRustCoverageInventoryRebuildEnabled()).toBe(false);
    expect(resolveRustCoverageInventoryRebuildEnabled("false")).toBe(false);
    expect(resolveRustCoverageInventoryRebuildEnabled("true")).toBe(true);
  });
  it("accepts only paired loopback URL and token settings", () => {
    const token = "synthetic-internal-token-".padEnd(32, "x");
    expect(resolveRustRunsConfig("http://127.0.0.1:7801/", token)).toEqual({
      rustRunsUrl: "http://127.0.0.1:7801",
      rustRunsToken: token,
    });
    expect(() => resolveRustRunsConfig("http://example.com", token)).toThrow("127.0.0.1");
    expect(() => resolveRustRunsConfig("http://127.0.0.1:7801", undefined)).toThrow("configured together");
  });
});
describe("Core database composition", () => {
  it("does not statically compose Enterprise AI entities", () => {
    const dataSource = createDataSource(createTestConfig());
    const names = ((dataSource.options.entities || []) as Array<{ name?: string }>).map((entity) => entity.name);

    expect(names).not.toContain("AiAnalysisResult");
    expect(names).not.toContain("AiAnalysisChatMessage");
    expect(names).not.toContain("KbArticle");
  });
});
