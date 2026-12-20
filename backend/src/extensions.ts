import { existsSync, readFileSync } from 'node:fs'
import { dirname, isAbsolute, relative, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

import {
  EXTENSION_SDK_API_VERSION,
  type ExtensionManifest,
  type ExtensionManifestFile,
  type ExtensionModule,
  type ExtensionRouteContext,
  type ExtensionRuntimeContext,
  type VeriqornBackendExtension,
} from '@veriqorn/extension-sdk'

import type { AppConfig } from './config'
import { HttpError } from './errors'
import { assertSafeOutboundUrl } from './outbound'
import type { ExtensionServiceRegistry } from './extension-service-registry'
import { ok, readAuthToken } from './http'
import { requireProjectRole, type AppServices } from './services'
import { TestResult } from './entities/test-result.entity'
import { TestRun } from './entities/test-run.entity'

export type LoadedBackendExtension = VeriqornBackendExtension & {
  modulePath: string
}

export type InitializedBackendExtension = {
  extension: LoadedBackendExtension
  services: Record<string, unknown>
  context: ExtensionRuntimeContext
  serviceRegistry: ExtensionServiceRegistry
}

export type BackendExtensionStatus = {
  id: string
  version: string
  displayName?: string
  requiredEntitlements: string[]
  entitled: boolean
  status: 'healthy' | 'degraded' | 'blocked' | 'failed'
  message?: string
}

const isRecord = (value: unknown): value is Record<string, unknown> => Boolean(value) && typeof value === 'object' && !Array.isArray(value)

const fail = (message: string): never => {
  throw new Error(`Invalid extension manifest: ${message}`)
}

const parseManifest = (value: unknown): ExtensionManifestFile => {
  if (!isRecord(value) || value.schemaVersion !== 1 || !Array.isArray(value.extensions)) {
    return fail('expected schemaVersion=1 and an extensions array')
  }

  const ids = new Set<string>()
  const extensions = value.extensions.map((entry, index) => {
    if (!isRecord(entry)) return fail(`extension at index ${index} is not an object`)
    const id = typeof entry.id === 'string' ? entry.id.trim() : ''
    const version = typeof entry.version === 'string' ? entry.version.trim() : ''
    const module = typeof entry.module === 'string' ? entry.module.trim() : ''
    const requiresCore = typeof entry.requiresCore === 'string' ? entry.requiresCore.trim() : ''
    const sdkApiVersion = typeof entry.sdkApiVersion === 'number' ? entry.sdkApiVersion : Number.NaN
    if (!id || !version || !module || !requiresCore || !Number.isInteger(sdkApiVersion)) {
      return fail(`extension at index ${index} has missing or invalid required fields`)
    }
    if (ids.has(id)) return fail(`duplicate extension id '${id}'`)
    ids.add(id)
    return {
      id,
      version,
      module,
      requiresCore,
      sdkApiVersion,
      ...(typeof entry.displayName === 'string' && entry.displayName.trim() ? { displayName: entry.displayName.trim() } : {}),
      ...(Array.isArray(entry.requiredEntitlements)
        ? { requiredEntitlements: entry.requiredEntitlements.filter((item): item is string => typeof item === 'string' && item.trim().length > 0).map((item) => item.trim()) }
        : {}),
    }
  })

  return { schemaVersion: 1, extensions }
}

const isWithinRoot = (root: string, candidate: string): boolean => {
  const relativePath = relative(root, candidate)
  return relativePath === '' || (!relativePath.startsWith('..') && !isAbsolute(relativePath))
}

const resolveModulePath = (entryModule: string, manifestPath: string, extensionRoot: string): string => {
  const candidate = isAbsolute(entryModule)
    ? resolve(entryModule)
    : resolve(dirname(manifestPath), entryModule)
  if (!isWithinRoot(extensionRoot, candidate)) {
    return fail(`module '${entryModule}' escapes configured extension root`)
  }
  if (!existsSync(candidate)) return fail(`module '${entryModule}' does not exist`)
  return candidate
}

const isCompatibleWithCore = (requiresCore: string, coreVersion: string): boolean => {
  // The first SDK deliberately accepts only exact versions, a wildcard, or
  // development builds. Full semver-range evaluation is added with release
  // automation before external Enterprise packages are published.
  return requiresCore === '*' || requiresCore === coreVersion || coreVersion === 'dev'
}

const assertDescriptor = (
  descriptor: VeriqornBackendExtension,
  manifest: ExtensionManifest,
  coreVersion: string,
): void => {
  if (!descriptor || typeof descriptor !== 'object') fail(`module '${manifest.id}' did not export an extension descriptor`)
  if (descriptor.manifest.id !== manifest.id) fail(`module id for '${manifest.id}' does not match manifest entry`)
  if (descriptor.manifest.version !== manifest.version) fail(`module version for '${manifest.id}' does not match manifest entry`)
  if (descriptor.manifest.sdkApiVersion !== EXTENSION_SDK_API_VERSION) {
    fail(`extension '${manifest.id}' requires SDK API ${descriptor.manifest.sdkApiVersion}; Core supports ${EXTENSION_SDK_API_VERSION}`)
  }
  if (manifest.sdkApiVersion !== EXTENSION_SDK_API_VERSION) {
    fail(`manifest for '${manifest.id}' requires SDK API ${manifest.sdkApiVersion}; Core supports ${EXTENSION_SDK_API_VERSION}`)
  }
  if (!isCompatibleWithCore(manifest.requiresCore, coreVersion)) {
    fail(`extension '${manifest.id}' requires Core '${manifest.requiresCore}', current Core is '${coreVersion}'`)
  }
}

export const loadBackendExtensions = async (config: AppConfig): Promise<LoadedBackendExtension[]> => {
  const manifestPath = config.extensionsManifestPath
  if (!manifestPath || !existsSync(manifestPath)) return []
  const extensionRoot = config.extensionsRoot ?? dirname(manifestPath)

  let parsed: unknown
  try {
    // Windows-authored JSON files may include a UTF-8 byte-order mark. Strip it
    // before parsing so the packaged Community manifest remains portable.
    parsed = JSON.parse(readFileSync(manifestPath, 'utf8').replace(/^\uFEFF/, ''))
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error)
    throw new Error(`Unable to read extension manifest '${manifestPath}': ${detail}`)
  }
  const manifest = parseManifest(parsed)
  const loaded: LoadedBackendExtension[] = []

  for (const entry of manifest.extensions) {
    const modulePath = resolveModulePath(entry.module, manifestPath, extensionRoot)
    let module: ExtensionModule
    try {
      module = await import(pathToFileURL(modulePath).href) as ExtensionModule
    } catch (error) {
      const detail = error instanceof Error ? error.message : String(error)
      throw new Error(`Unable to load extension '${entry.id}': ${detail}`)
    }
    const descriptor: VeriqornBackendExtension = module.extension ?? module.default ?? fail(`module '${entry.id}' has no 'extension' or default export`)
    assertDescriptor(descriptor, entry, config.platformVersion)
    loaded.push({ ...descriptor, modulePath })
  }

  return loaded
}

const createLogger = (extensionId: string) => ({
  debug: (message: string, fields?: Record<string, unknown>) => console.debug(`[extension:${extensionId}] ${message}`, fields ?? ''),
  info: (message: string, fields?: Record<string, unknown>) => console.info(`[extension:${extensionId}] ${message}`, fields ?? ''),
  warn: (message: string, fields?: Record<string, unknown>) => console.warn(`[extension:${extensionId}] ${message}`, fields ?? ''),
  error: (message: string, fields?: Record<string, unknown>) => console.error(`[extension:${extensionId}] ${message}`, fields ?? ''),
})

const createRuntimeContext = (extension: LoadedBackendExtension, config: AppConfig, services: AppServices): ExtensionRuntimeContext => {
  const prefix = `extensions:${extension.manifest.id}:`
  const authenticate = async (request: Request) => {
    const token = readAuthToken(request)
    if (!token) throw new HttpError(401, 'AUTH_REQUIRED', 'Authentication is required')
    const user = await services.auth.verify(token)
    return { id: user.sub, role: user.role, name: user.name }
  }
  return {
    extension: extension.manifest,
    coreVersion: config.platformVersion,
    entitlements: services.entitlements,
    settings: {
      get: (key) => services.settings.get(`${prefix}${key}`),
      set: (key, value) => services.settings.set(`${prefix}${key}`, value),
    },
    core: {
      database: {
        getRepository: (entity) => services.dataSource.getRepository(entity as never),
        getCoreRepository: (model) => services.dataSource.getRepository(model === 'testRun' ? TestRun : TestResult),
      },
      http: {
        authenticate,
        requireResultContext: async (request, resultId) => {
          const user = await authenticate(request)
          const results = services.extensionServices.get<{ getResultContext(resultId: string): Promise<{ projectId: string; testRunId: number } | null> }>('enterprise-ai', 'aiResults')
            ?? services.aiResults
          const context = await results.getResultContext(resultId)
          if (!context) throw new HttpError(404, 'TEST_RESULT_NOT_FOUND', 'Test result not found')
          const projectId = await requireProjectRole(services, { sub: user.id, role: user.role, name: user.name } as never, context.projectId)
          return { ...context, projectId, user }
        },
        ok: (request, data) => ok(request, data),
        createError: (status, code, message) => new HttpError(status, code, message),
        fail: (status, code, message) => { throw new HttpError(status, code, message) },
      },
      compatibilitySettings: {
        get: async (key, projectId) => {
          const catalogKind = key === "aiAnalysisIndexCatalog" ? "summary"
            : key === "aiAnalysisIndexCatalogFull" ? "full" : undefined;
          if (extension.manifest.id === "enterprise-ai" && config.rustAiIndexCatalogReadsEnabled
            && services.rustRuns && projectId && projectId.length <= 64 && !projectId.includes(":") && catalogKind) {
            const catalog = await services.rustRuns.getAiIndexCatalog(projectId, catalogKind);
            if (catalog !== undefined) return catalog;
          }
          const kbJobPrefix = "aiKbGenerationJob:";
          const kbJobProjectId = key.startsWith(kbJobPrefix) ? key.slice(kbJobPrefix.length) : "";
          if (extension.manifest.id === "enterprise-ai" && config.rustKbGenerationJobReadsEnabled
            && services.rustRuns && projectId === undefined && kbJobProjectId.length > 0
            && kbJobProjectId.length <= 64 && !kbJobProjectId.includes(":")) {
            const job = await services.rustRuns.getKbGenerationJob(kbJobProjectId);
            if (job !== undefined) return job;
          }
          const recommendationsPrefix = "testCoverageRecommendations:";
          const recommendationsProjectId = key.startsWith(recommendationsPrefix) ? key.slice(recommendationsPrefix.length) : "";
          if (extension.manifest.id === "enterprise-ai" && config.rustCoverageRecommendationsReadsEnabled
            && services.rustRuns && projectId === undefined && recommendationsProjectId.length > 0
            && recommendationsProjectId.length <= 64 && !recommendationsProjectId.includes(":")) {
            const recommendations = await services.rustRuns.getTestCoverageRecommendations(recommendationsProjectId);
            if (recommendations !== undefined) return recommendations;
          }
          const inventoryPrefix = "testCoverageInventory:";
          const inventoryProjectId = key.startsWith(inventoryPrefix) ? key.slice(inventoryPrefix.length) : "";
          if (extension.manifest.id === "enterprise-ai" && config.rustCoverageInventoryReadsEnabled
            && services.rustRuns && projectId === undefined && inventoryProjectId.length > 0
            && inventoryProjectId.length <= 64 && !inventoryProjectId.includes(":")) {
            const inventory = await services.rustRuns.getTestCoverageInventory(inventoryProjectId);
            if (inventory !== undefined) return inventory;
          }
          return services.settings.get(key, projectId);
        },
        set: async (key, value, projectId) => {
          const catalogKind = key === "aiAnalysisIndexCatalog" ? "summary"
            : key === "aiAnalysisIndexCatalogFull" ? "full" : undefined;
          if (extension.manifest.id === "enterprise-ai" && config.rustWritesEnabled
            && config.rustAiIndexCatalogWritesEnabled && services.rustRuns && projectId
            && projectId.length <= 64 && !projectId.includes(":") && catalogKind) {
            const written = await services.rustRuns.trySetAiIndexCatalog(projectId, catalogKind, value);
            if (written) return;
          }
          const inventoryPrefix = "testCoverageInventory:";
          const inventoryProjectId = key.startsWith(inventoryPrefix) ? key.slice(inventoryPrefix.length) : "";
          if (extension.manifest.id === "enterprise-ai" && config.rustWritesEnabled
            && config.rustCoverageInventoryWritesEnabled && services.rustRuns
            && projectId === undefined && inventoryProjectId.length > 0
            && inventoryProjectId.length <= 64 && !inventoryProjectId.includes(":")) {
            await services.rustRuns.setCoverageInventory(inventoryProjectId, value);
            return;
          }
          const recommendationsPrefix = "testCoverageRecommendations:";
          const recommendationsProjectId = key.startsWith(recommendationsPrefix) ? key.slice(recommendationsPrefix.length) : "";
          if (extension.manifest.id === "enterprise-ai" && config.rustWritesEnabled
            && config.rustCoverageRecommendationWritesEnabled && services.rustRuns
            && projectId === undefined && recommendationsProjectId.length > 0
            && recommendationsProjectId.length <= 64 && !recommendationsProjectId.includes(":")) {
            await services.rustRuns.setCoverageRecommendations(recommendationsProjectId, value);
            return;
          }
          await services.settings.set(key, value, projectId);
        },
        setIfAbsent: async (key, value, projectId) => services.settings.setIfAbsent(key, value, projectId),
      },
      ...(extension.manifest.id === 'enterprise-ai'
        && ((config.aiIndexCatalogAtomicPublishEnabled
          && !(config.rustWritesEnabled && config.rustAiIndexCatalogWritesEnabled)
          && Boolean(services.settings?.setAiIndexCatalogPair))
          || ((config.rustAiIndexCatalogPairReadsEnabled || config.rustAiIndexChunksEnabled || config.rustAiIndexTokensEnabled || config.rustAiRetrievalScoreEnabled || config.rustAiIndexDocFrequencyEnabled || config.rustAiIndexPathHintScoreEnabled || config.rustAiRetrievalPathHintBoostEnabled || config.rustAiRetrievalSymbolHintBoostEnabled || config.rustAiIndexJobShadowEnabled || config.rustAiIndexJobStoreEnabled || config.rustAiIndexJobEnqueueEnabled || config.rustAiIndexJobTerminalEnabled) && services.rustRuns))
        ? { indexing: {
          ...(config.aiIndexCatalogAtomicPublishEnabled
            && !(config.rustWritesEnabled && config.rustAiIndexCatalogWritesEnabled)
            && services.settings?.setAiIndexCatalogPair ? {
            publishCatalogPair: services.settings.setAiIndexCatalogPair.bind(services.settings),
          } : {}),
          ...(services.rustRuns ? {
          getCatalogPairSnapshot: config.rustAiIndexCatalogPairReadsEnabled ? services.rustRuns.getAiIndexCatalogPair.bind(services.rustRuns) : undefined,
          splitContent: config.rustAiIndexChunksEnabled ? services.rustRuns.splitIndexContent.bind(services.rustRuns) : undefined,
          tokenizeChunks: config.rustAiIndexTokensEnabled ? services.rustRuns.tokenizeIndexChunks.bind(services.rustRuns) : undefined,
          scoreRetrieval: config.rustAiRetrievalScoreEnabled ? services.rustRuns.scoreRetrieval.bind(services.rustRuns) : undefined,
          computeDocFrequency: config.rustAiIndexDocFrequencyEnabled ? services.rustRuns.computeAiIndexDocFrequency.bind(services.rustRuns) : undefined,
          scorePathHints: config.rustAiIndexPathHintScoreEnabled ? services.rustRuns.scoreAiIndexPathHints.bind(services.rustRuns) : undefined,
          scoreRetrievalPathHints: config.rustAiRetrievalPathHintBoostEnabled ? services.rustRuns.scoreAiRetrievalPathHints.bind(services.rustRuns) : undefined,
          scoreRetrievalSymbolHints: config.rustAiRetrievalSymbolHintBoostEnabled ? services.rustRuns.scoreAiRetrievalSymbolHints.bind(services.rustRuns) : undefined,
          shadowIndexJobTransition: config.rustAiIndexJobStoreEnabled
            ? services.rustRuns.persistAiIndexJobTransition.bind(services.rustRuns)
            : config.rustAiIndexJobShadowEnabled ? services.rustRuns.verifyAiIndexJobTransition.bind(services.rustRuns) : undefined,
          enqueueAiIndexJob: config.rustAiIndexJobEnqueueEnabled
            ? services.rustRuns.enqueueAiIndexJob.bind(services.rustRuns)
            : undefined,
          finalizeIndexJob: config.rustAiIndexJobTerminalEnabled ? services.rustRuns.finalizeIndexJob.bind(services.rustRuns) : undefined,
          getIndexJobTerminal: config.rustAiIndexJobTerminalEnabled ? services.rustRuns.getIndexJobTerminal.bind(services.rustRuns) : undefined,
          } : {}),
        } }
        : {}),
      ...(extension.manifest.id === 'enterprise-ai' && services.rustRuns
        && (config.rustAiFailureSynthesisEnabled || config.rustAiFailureReplyEnabled || config.rustAiFailurePromptEnabled || config.rustAiResultReadsEnabled || (config.rustWritesEnabled && config.rustAiResultWritesEnabled))
        ? { failureAnalysis: {
          synthesize: config.rustAiFailureSynthesisEnabled ? services.rustRuns.synthesizeFailureEvidence.bind(services.rustRuns) : undefined,
          getStored: config.rustAiResultReadsEnabled ? services.rustRuns.getStoredFailureAnalysis.bind(services.rustRuns) : undefined,
          parseProviderReply: config.rustAiFailureReplyEnabled ? services.rustRuns.parseFailureProviderReply.bind(services.rustRuns) : undefined,
          buildPrompt: config.rustAiFailurePromptEnabled ? services.rustRuns.buildFailureAnalysisPrompt.bind(services.rustRuns) : undefined,
          saveStored: config.rustWritesEnabled && config.rustAiResultWritesEnabled
            ? services.rustRuns.saveStoredFailureAnalysis.bind(services.rustRuns) : undefined,
        } }
        : {}),
      ...(extension.manifest.id === 'enterprise-ai'
        ? { knowledgeBase: {
          getArticle: async (projectId: string, slug: string) => {
            if (config.rustKbArticleReadsEnabled && services.rustRuns) {
              const article = await services.rustRuns.getKnowledgeBaseArticle(projectId, slug);
              if (article !== undefined) return article;
            }
            return services.kb.getArticle(projectId, slug);
          },
          listCategories: async (projectId: string): Promise<Array<{ category: string; count: number }> | undefined> => {
            if (config.rustKbCategoryReadsEnabled && services.rustRuns) {
              const categories = await services.rustRuns.listKnowledgeBaseCategories(projectId);
              if (categories !== undefined) return categories;
            }
            const categories: unknown = await services.kb.listCategories(projectId);
            if (!Array.isArray(categories) || !categories.every((entry) =>
              isRecord(entry) && typeof entry.category === 'string' && Number.isInteger(entry.count) && (entry.count as number) >= 0,
            )) return undefined;
            return categories as Array<{ category: string; count: number }>;
          },
          listArticles: async (projectId: string, category?: string): Promise<unknown[] | undefined> => {
            if (config.rustKbArticleListReadsEnabled && services.rustRuns) {
              const articles = await services.rustRuns.listKnowledgeBaseArticles(projectId, category);
              if (articles !== undefined) return articles;
            }
            const articles: unknown = await services.kb.listArticles(projectId, category);
            return Array.isArray(articles) ? articles : undefined;
          },
          getStatusSnapshot: async (projectId: string) => {
            if (config.rustKbStatusReadsEnabled && services.rustRuns) {
              return services.rustRuns.getKnowledgeBaseStatusSnapshot(projectId);
            }
            return undefined;
          },
        } }
        : {}),
      ...(extension.manifest.id === 'enterprise-ai' && config.rustCoverageSummaryEnabled && services.rustRuns
        ? { coverageSummary: { aggregate: services.rustRuns.getCoverageSummaryAggregate.bind(services.rustRuns) } }
        : {}),
      ...(extension.manifest.id === 'enterprise-ai' && services.rustRuns
        && (config.rustCoverageInventoryRebuildEnabled || config.rustCoverageBreakdownEnabled || config.rustCoverageModuleBreakdownEnabled || config.rustCoverageGapsEnabled)
        ? { coverageAnalysis: {
          ...(config.rustWritesEnabled && config.rustCoverageInventoryRebuildEnabled
            ? { rebuildInventory: services.rustRuns.rebuildCoverageInventory.bind(services.rustRuns) }
            : {}),
          ...(config.rustCoverageBreakdownEnabled
            ? { getBreakdown: services.rustRuns.getCoverageBreakdown.bind(services.rustRuns) }
            : {}),
          ...(config.rustCoverageModuleBreakdownEnabled
            ? { getModuleAggregates: services.rustRuns.getCoverageModuleAggregates.bind(services.rustRuns) }
            : {}),
          ...(config.rustCoverageGapsEnabled
            ? { getGaps: services.rustRuns.getCoverageGaps.bind(services.rustRuns) }
            : {}),
        } }
        : {}),
      projects: {
        resolveProjectId: (projectId) => services.projects.resolveProjectId(projectId),
        authorize: async (request, projectId, requiredRoles) => {
          const user = await authenticate(request)
          const resolvedProjectId = await requireProjectRole(
            services,
            { sub: user.id, role: user.role, name: user.name } as never,
            projectId,
            requiredRoles as never,
          )
          return { projectId: resolvedProjectId, user }
        },
      },
      workspace: {
        root: config.workspaceRoot,
        localRepositoryRoots: [...config.localRepositoryRoots],
      },
      network: {
        outboundAllowedHosts: [...config.outboundAllowedHosts],
        assertSafeOutboundUrl: async (url) => (await assertSafeOutboundUrl(url, config.outboundAllowedHosts, config.outboundPrivateAllowedOrigins)).toString(),
      },
    },
    logger: createLogger(extension.manifest.id),
  }
}

export const initializeBackendExtensions = async (
  config: AppConfig,
  services: AppServices,
  extensions: ReadonlyArray<LoadedBackendExtension>,
): Promise<InitializedBackendExtension[]> => {
  const initialized: InitializedBackendExtension[] = []
  for (const extension of extensions) {
    const context = createRuntimeContext(extension, config, services)
    const extensionServices = await extension.registerServices?.(context)
    services.extensionServices.register(extension.manifest.id, extensionServices ?? {})
    initialized.push({ extension, services: extensionServices ?? {}, context, serviceRegistry: services.extensionServices })
  }
  return initialized
}

export const registerBackendExtensionRoutes = (extension: InitializedBackendExtension): unknown => {
  if (!extension.extension.registerRoutes) return undefined
  const context: ExtensionRouteContext = { ...extension.context, services: extension.services }
  return extension.extension.registerRoutes(context)
}

/** Safe, implementation-free status intended for the Core edition endpoint. */
export const getBackendExtensionStatuses = async (
  extensions: ReadonlyArray<InitializedBackendExtension>,
): Promise<BackendExtensionStatus[]> => Promise.all(extensions.map(async ({ context, extension }) => {
  const requiredEntitlements = extension.manifest.requiredEntitlements ?? []
  const entitled = (await Promise.all(requiredEntitlements.map((id) => context.entitlements.has(id)))).every(Boolean)
  if (!entitled) {
    return {
      id: extension.manifest.id,
      version: extension.manifest.version,
      ...(extension.manifest.displayName ? { displayName: extension.manifest.displayName } : {}),
      requiredEntitlements,
      entitled: false,
      status: 'blocked',
      message: 'The extension is installed but required entitlements are unavailable.',
    }
  }
  try {
    const health = await extension.health?.()
    return {
      id: extension.manifest.id,
      version: extension.manifest.version,
      ...(extension.manifest.displayName ? { displayName: extension.manifest.displayName } : {}),
      requiredEntitlements,
      entitled: true,
      status: health?.status ?? 'healthy',
      ...(health?.message ? { message: health.message } : {}),
    }
  } catch {
    return {
      id: extension.manifest.id,
      version: extension.manifest.version,
      ...(extension.manifest.displayName ? { displayName: extension.manifest.displayName } : {}),
      requiredEntitlements,
      entitled: true,
      status: 'failed',
      message: 'The extension health check failed.',
    }
  }
}))

export const startBackendExtensions = async (extensions: ReadonlyArray<InitializedBackendExtension>): Promise<void> => {
  for (const extension of extensions) {
    if (extension.extension.start) await extension.extension.start(extension.context)
  }
}

export const stopBackendExtensions = async (extensions: ReadonlyArray<InitializedBackendExtension>): Promise<void> => {
  for (const extension of [...extensions].reverse()) {
    try {
      if (extension.extension.stop) await extension.extension.stop()
    } finally {
      extension.serviceRegistry.unregister(extension.extension.manifest.id)
    }
  }
}
