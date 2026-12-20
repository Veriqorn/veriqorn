/**
 * Stable extension contracts shared by Veriqorn Core and first-party
 * Enterprise modules. This package deliberately contains no application
 * implementation, database connection, or license issuer material.
 */

export const EXTENSION_SDK_API_VERSION = 1 as const

export type ExtensionHealthStatus = 'healthy' | 'degraded' | 'blocked' | 'failed'

export type ExtensionManifest = {
  id: string
  version: string
  sdkApiVersion: number
  requiresCore: string
  displayName?: string
  requiredEntitlements?: string[]
}

export type ExtensionHealth = {
  status: ExtensionHealthStatus
  message?: string
  details?: Record<string, string | number | boolean | null>
}

export type ExtensionCapability = {
  id: string
  enabled: boolean
  reason?: 'not_entitled' | 'dependency_unavailable' | 'not_installed' | 'incompatible_extension'
  limit?: number
}

export type ExtensionLogger = {
  debug(message: string, fields?: Record<string, unknown>): void
  info(message: string, fields?: Record<string, unknown>): void
  warn(message: string, fields?: Record<string, unknown>): void
  error(message: string, fields?: Record<string, unknown>): void
}

export type EntitlementPort = {
  has(id: string): Promise<boolean>
  limit(id: string): Promise<number | null>
  assert(id: string): Promise<void>
}

export type ExtensionSettingsPort = {
  get(key: string): Promise<string | null>
  set(key: string, value: string): Promise<void>
  delete?(key: string): Promise<void>
}

/** Legacy first-party settings with an explicit optional project scope. */
export type ExtensionCompatibilitySettingsPort = {
  get(key: string, projectId?: string): Promise<string | null>
  set(key: string, value: string, projectId?: string): Promise<void>
  setIfAbsent?(key: string, value: string, projectId?: string): Promise<boolean>
}

/** Opaque database adapter; the SDK deliberately does not expose TypeORM. */
export type ExtensionDatabasePort = {
  getRepository(entity: unknown): unknown
  /**
   * Gives a first-party extension an opaque repository for a documented Core
   * model. The entity class itself deliberately remains an internal Core API.
   */
  getCoreRepository(model: 'testRun' | 'testResult'): unknown
}

/** Minimal HTTP boundary for first-party route contributions. */
export type ExtensionHttpPort = {
  authenticate(request: Request): Promise<{ id: string; role: string; name: string }>
  requireResultContext(request: Request, resultId: string): Promise<{
    projectId: string
    testRunId: number
    user: { id: string; role: string; name: string }
  }>
  ok(request: Request, data: unknown): unknown
  /** Creates a Core-normalized error without exposing the Core error class. */
  createError(status: number, code: string, message: string): Error
  fail(status: number, code: string, message: string): never
}

export type ExtensionFailureAnalysisWrite = {
  allureId: string | null
  summary: string
  likelyRootCauses: string[]
  confidence: number
  evidence: readonly unknown[]
  warnings: string[]
  model: string
}

export type ExtensionParsedFailureAnalysis = {
  summary: string
  likelyRootCauses: string[]
  confidence: number | null
}

export type ExtensionCorePorts = {
  database: ExtensionDatabasePort
  http: ExtensionHttpPort
  /**
   * Compatibility settings explicitly exposed to first-party extensions while
   * legacy settings keys are being adopted. New extension settings belong in
   * the namespaced `settings` port above.
   */
  compatibilitySettings: ExtensionCompatibilitySettingsPort
  /** Optional local tokenizer for chunks already read from approved repositories. */
  indexing?: {
    /** Atomically persist the project-scoped raw summary/full pair before installing a prepared catalog. */
    publishCatalogPair?(projectId: string, summary: string, full: string): Promise<void>
    /** Coherent raw pair snapshot; createdOrder is an optional terminal watermark, not a proof of legacy-writer ordering. */
    getCatalogPairSnapshot?(projectId: string): Promise<{ projectId: string; summary: string; full: string; createdOrder: string | null } | undefined>
    splitContent?(content: string): Promise<string[] | undefined>
    tokenizeChunks?(pieces: readonly string[]): Promise<string[][] | undefined>
    computeDocFrequency?(projectId: string, chunks: readonly (readonly string[])[]): Promise<Array<{ token: string; count: number }> | undefined>
    scorePathHints?(projectId: string, filePaths: readonly string[], hints: readonly string[]): Promise<number[] | undefined>
    scoreRetrievalPathHints?(projectId: string, filePaths: readonly string[], hints: readonly string[]): Promise<number[] | undefined>
    scoreRetrievalSymbolHints?(projectId: string, chunks: readonly { filePath: string; content: string }[], hints: readonly string[]): Promise<number[] | undefined>
    shadowIndexJobTransition?(request: { projectId: string; jobId: string; sequence: number; before: unknown; event: unknown; expectedAfter: unknown }): Promise<boolean>
    enqueueAiIndexJob?(request: { projectId: string; jobId: string; repositoryIds?: string[]; state: unknown }): Promise<boolean>
    finalizeIndexJob?(request: IndexJobTerminalRequest): Promise<IndexJobTerminalReceipt | undefined>
    getIndexJobTerminal?(projectId: string, jobId: string): Promise<IndexJobTerminalReceipt | undefined>
    scoreRetrieval?(input: { projectId: string; topK: number; terms: Array<{ token: string; idfBits: string }>; chunks: Array<{ tokens: string[]; boost: number }> }): Promise<Array<{ index: number; relevance: number }> | undefined>
  }
  /** Optional local computation for first-party failure analysis. No provider or database access. */
  failureAnalysis?: {
    synthesize?(evidence: ReadonlyArray<{ source: string; title: string }>, runId: number): Promise<{
      summary: string
      likelyRootCauses: string[]
    } | undefined>
    /** Reads only after checking access to the result and obtaining its canonical project and run. */
    getStored?(projectId: string, runId: number, resultId: string): Promise<unknown | null | undefined>
    /** Returns false only before dispatch, so a selected writer cannot be retried elsewhere. */
    saveStored?(projectId: string, runId: number, resultId: string, analysis: ExtensionFailureAnalysisWrite): Promise<boolean>
    parseProviderReply?(content: string): Promise<ExtensionParsedFailureAnalysis | undefined>
    buildPrompt?(projectId: string, testRunId: number, resultId: string, input: { testName: string; failureMessage: string; stackTrace: string; evidence: Array<{ source: string; title: string; uri: string; relevanceScore: number; snippet?: string }> }): Promise<string | undefined>
  }
  /** Optional project-scoped read for an Enterprise KB article after Core authorizes its project. */
  knowledgeBase?: {
    getArticle?(projectId: string, slug: string): Promise<unknown | null | undefined>
    listCategories?(projectId: string): Promise<Array<{ category: string; count: number }> | undefined>
    listArticles?(projectId: string, category?: string): Promise<unknown[] | undefined>
    getStatusSnapshot?(projectId: string): Promise<{
      articleCount: number
      lastGeneratedAt: string | null
      indexVersion: string | null
    } | undefined>
  }
  /** Optional bounded project-scoped aggregate for Enterprise coverage summary calculations. */
  coverageSummary?: {
    aggregate(projectId: string): Promise<{
      weightedCoverageSum: number
      riskWeightSum: number
      confidenceWeightedSum: number
      totalUnits: number
      coveredUnits: number
    } | undefined>
  }
  /** Optional computed per-unit coverage details for the Enterprise AI extension. */
  coverageAnalysis?: {
    rebuildInventory?(input: {
      projectId: string
      includeImportedRunResults: boolean
      indexedTestFiles: number
      indexedTestUnitIds: string[]
      generatedAt: string
      units: Array<{
        unitId: string
        unitType: "api_endpoint" | "domain_operation" | "ui_flow"
        moduleKey: string
        displayName: string
        isCritical: boolean
        testKeywords: string[]
      }>
    }): Promise<{
      projectId: string
      indexedTestFiles: number
      totalUnits: number
      units: Array<{
        unitId: string
        unitType: "api_endpoint" | "domain_operation" | "ui_flow"
        moduleKey: string
        displayName: string
        isCritical: boolean
        evidence: {
          codePresence: number
          indexedTestPresence: number
          testPresence: number
          executionFreshness: number
          executionStability: number
          assertionDepth: number
          incidentLink: number
        }
      }>
      generatedAt: string
    }>
    getBreakdown?(projectId: string): Promise<Array<{
      unitId: string
      displayName: string
      moduleKey: string
      effectiveCoverage: number
      riskWeight: number
      unitConfidence: number
      evidence: {
        codePresence: number
        indexedTestPresence: number
        testPresence: number
        executionFreshness: number
        executionStability: number
        assertionDepth: number
        incidentLink: number
      }
    }> | undefined>
    getModuleAggregates?(projectId: string): Promise<Array<{
      moduleKey: string
      coverageSum: number
      weightSum: number
      total: number
      covered: number
      confidenceSum: number
    }> | undefined>
    getGaps?(projectId: string): Promise<Array<{
      unitId: string
      displayName: string
      moduleKey: string
      effectiveCoverage: number
      riskWeight: number
      priority: "critical" | "high" | "medium" | "low"
      reason: string
    }> | undefined>
  }
  /** Project identity resolution; Core keeps project authorization/identity ownership. */
  projects: {
    resolveProjectId(projectId?: string): Promise<string>
    authorize(request: Request, projectId: string, requiredRoles?: string[]): Promise<{
      projectId: string
      user: { id: string; role: string; name: string }
    }>
  }
  /** Read-only filesystem boundary for extensions that process approved local sources. */
  workspace: {
    root: string
    localRepositoryRoots: string[]
  }
  /** Declarative outbound policy supplied by Core; extensions never read env directly. */
  network: {
    outboundAllowedHosts: string[]
    /** Validates an extension's outbound HTTP(S) destination against Core policy. */
    assertSafeOutboundUrl(url: string): Promise<string>
  }
}

export type ExtensionRuntimeContext = {
  extension: ExtensionManifest
  coreVersion: string
  entitlements: EntitlementPort
  settings: ExtensionSettingsPort
  core: ExtensionCorePorts
  logger: ExtensionLogger
}

export type ExtensionRouteContext = ExtensionRuntimeContext & {
  /** Services returned by this extension's own registerServices hook. */
  services: Record<string, unknown>
}

/**
 * `unknown` keeps this package independent from Elysia and TypeORM. Core owns
 * the adapters and validates concrete route/entity/migration contributions.
 */
export type VeriqornBackendExtension = {
  manifest: ExtensionManifest
  entities?: unknown[]
  migrations?: unknown[]
  registerServices?(context: ExtensionRuntimeContext): Promise<Record<string, unknown>> | Record<string, unknown>
  registerRoutes?(context: ExtensionRouteContext): unknown
  start?(context: ExtensionRuntimeContext): Promise<void>
  stop?(): Promise<void>
  health?(): Promise<ExtensionHealth>
}

export type ExtensionModule = {
  default?: VeriqornBackendExtension
  extension?: VeriqornBackendExtension
}

export type ExtensionManifestFile = {
  schemaVersion: 1
  extensions: Array<ExtensionManifest & { module: string }>
}

export type FrontendNavigationContribution = {
  id: string
  label: string
  href: string
  /** Icon understood by the Core sidebar for this contribution. */
  icon?: 'bot' | 'shield'
  /** Open the contribution in the standalone Knowledge Base application. */
  external?: boolean
  requiredEntitlement?: string
  order?: number
}

export type FrontendSettingsContribution = {
  id: string
  title: string
  /** Settings route section selected when this contribution is opened. */
  section?: string
  requiredEntitlement?: string
  order?: number
  /** Opaque React component rendered by the Core Settings slot. */
  component: unknown
}

/** Stable, read-only context passed to a contributed result-detail tab. */
export type FrontendResultDetailContext = {
  projectId: string
  launchId: string
  resultId: string
  result: unknown
}

/** React remains opaque; Core owns tab layout and supplies the context above. */
export type FrontendResultDetailContribution = {
  id: string
  label: string
  requiredEntitlement?: string
  order?: number
  component: unknown
}

/** React is intentionally opaque to keep the SDK framework-light. */
export type FrontendRouteContribution = {
  id: string
  path: string
  requiredEntitlement?: string
  component: unknown
}

export type VeriqornFrontendExtension = {
  manifest: ExtensionManifest
  navigation?: FrontendNavigationContribution[]
  settings?: FrontendSettingsContribution[]
  resultDetails?: FrontendResultDetailContribution[]
  routes?: FrontendRouteContribution[]
}

/** Runtime bridge intentionally exposed by the Core frontend to same-origin extensions. */
export type FrontendExtensionHost = {
  activeProjectId: string | null
  /**
   * The React module instance used by Core. Extensions must use this runtime
   * rather than bundling a second React copy, so hooks remain valid when a
   * contributed component is rendered by Core.
   */
  react: unknown
  api: {
    request<T>(path: string, init?: RequestInit): Promise<T>
    /** Authenticated same-origin request that preserves a streaming response body. */
    requestRaw(path: string, init?: RequestInit): Promise<Response>
  }
  isProLicensed: boolean
  user: { id: string; name: string; role: string } | null
}

declare global {
  // eslint-disable-next-line no-var
  var __VERIQORN_FRONTEND_EXTENSION_HOST__: FrontendExtensionHost | undefined
}

export const getFrontendExtensionHost = (): FrontendExtensionHost => {
  const host = globalThis.__VERIQORN_FRONTEND_EXTENSION_HOST__
  if (!host) throw new Error('Veriqorn frontend extension host is unavailable')
  return host
}
export type IndexJobTerminalRequest = {
  projectId: string; jobId: string; workerId: string; claimId: string; fence: string;
  status: 'completed' | 'failed'; state: unknown; catalog?: { summary: string; full: string }
}
export type IndexJobTerminalReceipt = {
  projectId: string; jobId: string; fence: string; status: 'completed' | 'failed';
  createdOrder: string; published: boolean; state: unknown; requestDigest: string
}
