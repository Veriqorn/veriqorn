import { mkdirSync, rmSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'

import { afterEach, describe, expect, test } from 'bun:test'

import { loadBackendExtensions } from '../src/extensions'
import { getBackendExtensionStatuses, initializeBackendExtensions, stopBackendExtensions } from '../src/extensions'
import { createApp } from '../src/app'
import { createTestConfig, createTestServices } from './test-helpers'

const tmpRoot = join(import.meta.dir, '.tmp-extensions')

const configFor = (manifestPath?: string) => ({
  extensionsManifestPath: manifestPath,
  extensionsRoot: tmpRoot,
  platformVersion: 'dev',
}) as never

afterEach(() => {
  rmSync(tmpRoot, { recursive: true, force: true })
})

describe('extension manifest loader', () => {
  test('exposes scoped Rust document-frequency computation only to enabled Enterprise AI', async () => {
    const rustCalls: string[] = []
    const run = async (extensionId: string, enabled: boolean) => {
      const config = createTestConfig({ rustAiIndexDocFrequencyEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { computeAiIndexDocFrequency: async (projectId: string, chunks: readonly (readonly string[])[]) => {
          rustCalls.push(`${projectId}:${chunks.length}`)
          return [{ token: 'alpha', count: 1 }]
        } } as never,
      } })
      const extension = {
        manifest: { id: extensionId, version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { indexing?: { computeDocFrequency?: (projectId: string, chunks: readonly (readonly string[])[]) => Promise<Array<{ token: string; count: number }> | undefined> } } }) => ({
          result: core.indexing?.computeDocFrequency
            ? await core.indexing.computeDocFrequency('project-a', [['alpha', 'alpha']])
            : 'disabled',
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return initialized?.services
    }

    await expect(run('enterprise-ai', true)).resolves.toEqual({ result: [{ token: 'alpha', count: 1 }] })
    await expect(run('enterprise-ai', false)).resolves.toEqual({ result: 'disabled' })
    await expect(run('other-extension', true)).resolves.toEqual({ result: 'disabled' })
    expect(rustCalls).toEqual(['project-a:1'])
  })

  test('exposes scoped Rust path-hint scoring only to enabled Enterprise AI', async () => {
    const rustCalls: string[] = []
    const run = async (extensionId: string, enabled: boolean) => {
      const config = createTestConfig({ rustAiIndexPathHintScoreEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { scoreAiIndexPathHints: async (projectId: string, filePaths: readonly string[], hints: readonly string[]) => {
          rustCalls.push(`${projectId}:${filePaths.length}:${hints.length}`)
          return [15]
        } } as never,
      } })
      const extension = {
        manifest: { id: extensionId, version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { indexing?: { scorePathHints?: (projectId: string, filePaths: readonly string[], hints: readonly string[]) => Promise<number[] | undefined> } } }) => ({
          result: core.indexing?.scorePathHints
            ? await core.indexing.scorePathHints('project-a', ['src/auth.ts'], ['auth.ts'])
            : 'disabled',
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return initialized?.services
    }

    await expect(run('enterprise-ai', true)).resolves.toEqual({ result: [15] })
    await expect(run('enterprise-ai', false)).resolves.toEqual({ result: 'disabled' })
    await expect(run('other-extension', true)).resolves.toEqual({ result: 'disabled' })
    expect(rustCalls).toEqual(['project-a:1:1'])
  })

  test('exposes legacy retrieval path-hint scoring only to enabled Enterprise AI', async () => {
    const rustCalls: string[] = []
    const run = async (extensionId: string, enabled: boolean) => {
      const config = createTestConfig({ rustAiRetrievalPathHintBoostEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { scoreAiRetrievalPathHints: async (projectId: string, filePaths: readonly string[], hints: readonly string[]) => {
          rustCalls.push(`${projectId}:${filePaths.length}:${hints.length}`)
          return [2]
        } } as never,
      } })
      const extension = {
        manifest: { id: extensionId, version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { indexing?: { scoreRetrievalPathHints?: (projectId: string, filePaths: readonly string[], hints: readonly string[]) => Promise<number[] | undefined> } } }) => ({
          result: core.indexing?.scoreRetrievalPathHints
            ? await core.indexing.scoreRetrievalPathHints('project-a', ['src/auth.ts'], ['auth'])
            : 'disabled',
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return initialized?.services
    }

    await expect(run('enterprise-ai', true)).resolves.toEqual({ result: [2] })
    await expect(run('enterprise-ai', false)).resolves.toEqual({ result: 'disabled' })
    await expect(run('other-extension', true)).resolves.toEqual({ result: 'disabled' })
    expect(rustCalls).toEqual(['project-a:1:1'])
  })

  test('exposes legacy retrieval symbol-hint scoring only to enabled Enterprise AI', async () => {
    const rustCalls: string[] = []
    const run = async (extensionId: string, enabled: boolean) => {
      const config = createTestConfig({ rustAiRetrievalSymbolHintBoostEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { scoreAiRetrievalSymbolHints: async (projectId: string, chunks: readonly { filePath: string; content: string }[], hints: readonly string[]) => {
          rustCalls.push(`${projectId}:${chunks.length}:${hints.length}`)
          return [3]
        } } as never,
      } })
      const extension = {
        manifest: { id: extensionId, version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { indexing?: { scoreRetrievalSymbolHints?: (projectId: string, chunks: readonly { filePath: string; content: string }[], hints: readonly string[]) => Promise<number[] | undefined> } } }) => ({
          result: core.indexing?.scoreRetrievalSymbolHints
            ? await core.indexing.scoreRetrievalSymbolHints('project-a', [{ filePath: 'src/auth.ts', content: 'auth' }], ['auth'])
            : 'disabled',
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return initialized?.services
    }

    await expect(run('enterprise-ai', true)).resolves.toEqual({ result: [3] })
    await expect(run('enterprise-ai', false)).resolves.toEqual({ result: 'disabled' })
    await expect(run('other-extension', true)).resolves.toEqual({ result: 'disabled' })
    expect(rustCalls).toEqual(['project-a:1:1'])
  })

  test('routes the optional Enterprise KB article port through Rust and falls back to Bun', async () => {
    const article = { projectId: 'project-a', slug: 'install' }
    const run = async (options: {
      enabled: boolean
      rustResult?: unknown
      rustConfigured?: boolean
    }) => {
      let rustCalls = 0
      let bunCalls = 0
      const config = createTestConfig({ rustKbArticleReadsEnabled: options.enabled })
      const services = createTestServices({ config, services: {
        rustRuns: options.rustConfigured === false ? undefined : {
          getKnowledgeBaseArticle: async () => { rustCalls++; return options.rustResult }
        } as never,
        kb: { getArticle: async () => { bunCalls++; return { ...article, provider: 'bun' } } } as never,
      } })
      const extension = {
        manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { knowledgeBase?: { getArticle(projectId: string, slug: string): Promise<unknown | null | undefined> } } }) => ({
          article: await core.knowledgeBase?.getArticle('project-a', 'install'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { article: initialized?.services.article, rustCalls, bunCalls }
    }

    await expect(run({ enabled: true, rustResult: article })).resolves.toEqual({ article, rustCalls: 1, bunCalls: 0 })
    await expect(run({ enabled: true, rustResult: null })).resolves.toEqual({ article: null, rustCalls: 1, bunCalls: 0 })
    await expect(run({ enabled: true, rustResult: undefined })).resolves.toEqual({
      article: { ...article, provider: 'bun' }, rustCalls: 1, bunCalls: 1,
    })
    await expect(run({ enabled: false, rustResult: article })).resolves.toEqual({
      article: { ...article, provider: 'bun' }, rustCalls: 0, bunCalls: 1,
    })
    await expect(run({ enabled: true, rustConfigured: false })).resolves.toEqual({
      article: { ...article, provider: 'bun' }, rustCalls: 0, bunCalls: 1,
    })
  })

  test('routes optional KB category reads through Rust only when enabled', async () => {
    const rustCategories = [{ category: 'setup', count: 2 }]
    const run = async (enabled: boolean, rustResult?: Array<{ category: string; count: number }>) => {
      let rustCalls = 0
      let bunCalls = 0
      const config = createTestConfig({ rustKbCategoryReadsEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { listKnowledgeBaseCategories: async () => { rustCalls++; return rustResult } } as never,
        kb: { listCategories: async () => { bunCalls++; return [{ category: 'provider', count: 9 }] } } as never,
      } })
      const extension = {
        manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { knowledgeBase?: { listCategories(projectId: string): Promise<Array<{ category: string; count: number }> | undefined> } } }) => ({
          categories: await core.knowledgeBase?.listCategories('project-a'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { categories: initialized?.services.categories, rustCalls, bunCalls }
    }

    await expect(run(true, rustCategories)).resolves.toEqual({ categories: rustCategories, rustCalls: 1, bunCalls: 0 })
    await expect(run(true, [])).resolves.toEqual({ categories: [], rustCalls: 1, bunCalls: 0 })
    await expect(run(true)).resolves.toEqual({ categories: [{ category: 'provider', count: 9 }], rustCalls: 1, bunCalls: 1 })
    await expect(run(false, rustCategories)).resolves.toEqual({ categories: [{ category: 'provider', count: 9 }], rustCalls: 0, bunCalls: 1 })
  })

  test('routes optional KB article-list reads through Rust only when enabled', async () => {
    const rustArticles = [{ projectId: 'project-a', slug: 'install', category: 'setup' }]
    const run = async (enabled: boolean, rustResult?: typeof rustArticles) => {
      let rustCalls = 0
      let bunCalls = 0
      const config = createTestConfig({ rustKbArticleListReadsEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { listKnowledgeBaseArticles: async (_projectId: string, category?: string) => {
          rustCalls++
          expect(category).toBe('setup')
          return rustResult
        } } as never,
        kb: { listArticles: async (_projectId: string, category?: string) => {
          bunCalls++
          expect(category).toBe('setup')
          return [{ ...rustArticles[0], source: 'bun' }]
        } } as never,
      } })
      const extension = {
        manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { knowledgeBase?: { listArticles(projectId: string, category?: string): Promise<unknown[] | undefined> } } }) => ({
          articles: await core.knowledgeBase?.listArticles('project-a', 'setup'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { articles: initialized?.services.articles, rustCalls, bunCalls }
    }

    await expect(run(true, rustArticles)).resolves.toEqual({ articles: rustArticles, rustCalls: 1, bunCalls: 0 })
    await expect(run(true, [])).resolves.toEqual({ articles: [], rustCalls: 1, bunCalls: 0 })
    await expect(run(true)).resolves.toEqual({ articles: [{ ...rustArticles[0], source: 'bun' }], rustCalls: 1, bunCalls: 1 })
    await expect(run(false, rustArticles)).resolves.toEqual({ articles: [{ ...rustArticles[0], source: 'bun' }], rustCalls: 0, bunCalls: 1 })
  })

  test('routes only the Enterprise coverage inventory setting through Rust when enabled', async () => {
    const run = async (options: {
      enabled: boolean
      rustResult?: string | null
      rustConfigured?: boolean
      extensionId?: string
    }) => {
      const rustReads: string[] = []
      const bunReads: string[] = []
      const config = createTestConfig({ rustCoverageInventoryReadsEnabled: options.enabled })
      const services = createTestServices({ config, services: {
        rustRuns: options.rustConfigured === false ? undefined : {
          getTestCoverageInventory: async (projectId: string) => { rustReads.push(projectId); return options.rustResult }
        } as never,
        settings: {
          get: async (key: string, projectId?: string) => {
            bunReads.push(projectId ? key + ':' + projectId : key)
            return 'bun:' + (projectId ? key + ':' + projectId : key)
          },
          set: async () => undefined,
        } as never,
      } })
      const extension = {
        manifest: { id: options.extensionId ?? 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { compatibilitySettings: { get(key: string, projectId?: string): Promise<string | null> } } }) => ({
          inventory: await core.compatibilitySettings.get('testCoverageInventory:project-a'),
          projectScoped: await core.compatibilitySettings.get('testCoverageInventory:project-a', 'project-b'),
          unrelated: await core.compatibilitySettings.get('unrelated-secret-key'),
          otherInventory: await core.compatibilitySettings.get('testCoverageInventory:project-a:other'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustReads, bunReads }
    }

    const raw = JSON.stringify({ projectId: 'project-a', totalUnits: 1, units: [], generatedAt: null })
    await expect(run({ enabled: true, rustResult: raw })).resolves.toEqual({
      values: {
        inventory: raw,
        projectScoped: 'bun:testCoverageInventory:project-a:project-b',
        unrelated: 'bun:unrelated-secret-key',
        otherInventory: 'bun:testCoverageInventory:project-a:other',
      },
      rustReads: ['project-a'],
      bunReads: ['testCoverageInventory:project-a:project-b', 'unrelated-secret-key', 'testCoverageInventory:project-a:other'],
    })
    await expect(run({ enabled: true, rustResult: null })).resolves.toMatchObject({
      values: { inventory: null },
      rustReads: ['project-a'],
    })
    await expect(run({ enabled: true, rustResult: undefined })).resolves.toMatchObject({
      values: { inventory: 'bun:testCoverageInventory:project-a' },
      rustReads: ['project-a'],
    })
    await expect(run({ enabled: false, rustResult: raw })).resolves.toMatchObject({
      values: { inventory: 'bun:testCoverageInventory:project-a' },
      rustReads: [],
    })
    await expect(run({ enabled: true, rustConfigured: false })).resolves.toMatchObject({
      values: { inventory: 'bun:testCoverageInventory:project-a' },
      rustReads: [],
    })
    await expect(run({ enabled: true, rustResult: raw, extensionId: 'other-extension' })).resolves.toMatchObject({
      values: { inventory: 'bun:testCoverageInventory:project-a' },
      rustReads: [],
    })
  })

  test('routes only the Enterprise coverage recommendations setting through Rust when enabled', async () => {
    const run = async (options: {
      enabled: boolean
      rustResult?: string | null
      rustConfigured?: boolean
      extensionId?: string
    }) => {
      const rustReads: string[] = []
      const bunReads: string[] = []
      const config = createTestConfig({ rustCoverageRecommendationsReadsEnabled: options.enabled })
      const services = createTestServices({ config, services: {
        rustRuns: options.rustConfigured === false ? undefined : {
          getTestCoverageRecommendations: async (projectId: string) => { rustReads.push(projectId); return options.rustResult }
        } as never,
        settings: {
          get: async (key: string, projectId?: string) => {
            bunReads.push(projectId ? key + ':' + projectId : key)
            return 'bun:' + (projectId ? key + ':' + projectId : key)
          },
          set: async () => undefined,
        } as never,
      } })
      const extension = {
        manifest: { id: options.extensionId ?? 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { compatibilitySettings: { get(key: string, projectId?: string): Promise<string | null> } } }) => ({
          recommendations: await core.compatibilitySettings.get('testCoverageRecommendations:project-a'),
          projectScoped: await core.compatibilitySettings.get('testCoverageRecommendations:project-a', 'project-b'),
          unrelated: await core.compatibilitySettings.get('unrelated-secret-key'),
          otherRecommendations: await core.compatibilitySettings.get('testCoverageRecommendations:project-a:other'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustReads, bunReads }
    }

    const raw = JSON.stringify({ items: [{ id: 'recommendation-1', unitId: 'GET:/runs' }] })
    await expect(run({ enabled: true, rustResult: raw })).resolves.toEqual({
      values: {
        recommendations: raw,
        projectScoped: 'bun:testCoverageRecommendations:project-a:project-b',
        unrelated: 'bun:unrelated-secret-key',
        otherRecommendations: 'bun:testCoverageRecommendations:project-a:other',
      },
      rustReads: ['project-a'],
      bunReads: ['testCoverageRecommendations:project-a:project-b', 'unrelated-secret-key', 'testCoverageRecommendations:project-a:other'],
    })
    await expect(run({ enabled: true, rustResult: null })).resolves.toMatchObject({
      values: { recommendations: null },
      rustReads: ['project-a'],
    })
    await expect(run({ enabled: true, rustResult: undefined })).resolves.toMatchObject({
      values: { recommendations: 'bun:testCoverageRecommendations:project-a' },
      rustReads: ['project-a'],
    })
    await expect(run({ enabled: false, rustResult: raw })).resolves.toMatchObject({
      values: { recommendations: 'bun:testCoverageRecommendations:project-a' },
      rustReads: [],
    })
    await expect(run({ enabled: true, rustConfigured: false })).resolves.toMatchObject({
      values: { recommendations: 'bun:testCoverageRecommendations:project-a' },
      rustReads: [],
    })
    await expect(run({ enabled: true, rustResult: raw, extensionId: 'other-extension' })).resolves.toMatchObject({
      values: { recommendations: 'bun:testCoverageRecommendations:project-a' },
      rustReads: [],
    })
  })

  test('routes only exact Enterprise coverage recommendation writes through Rust behind both write gates', async () => {
    const run = async (options: {
      enabled: boolean
      writesEnabled: boolean
      rustConfigured?: boolean
      extensionId?: string
    }) => {
      const rustWrites: string[] = []
      const bunWrites: string[] = []
      const config = createTestConfig({
        rustWritesEnabled: options.writesEnabled,
        rustCoverageRecommendationWritesEnabled: options.enabled,
      })
      const services = createTestServices({ config, services: {
        rustRuns: options.rustConfigured === false ? undefined : {
          setCoverageRecommendations: async (projectId: string, value: string) => { rustWrites.push(`${projectId}:${value}`) },
        } as never,
        settings: {
          get: async () => null,
          set: async (key: string, value: string, projectId?: string) => {
            bunWrites.push(`${key}:${value}:${projectId ?? ''}`)
          },
        } as never,
      } })
      const extension = {
        manifest: { id: options.extensionId ?? 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { compatibilitySettings: {
          set(key: string, value: string, projectId?: string): Promise<void>
        } } }) => {
          await core.compatibilitySettings.set('testCoverageRecommendations:project-a', 'payload')
          await core.compatibilitySettings.set('unrelated', 'other')
          await core.compatibilitySettings.set('testCoverageRecommendations:project-a:other', 'other-key')
          await core.compatibilitySettings.set('testCoverageRecommendations:project-b', 'scoped', 'project-c')
          return { ok: true }
        },
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustWrites, bunWrites }
    }

    await expect(run({ enabled: true, writesEnabled: true })).resolves.toEqual({
      values: { ok: true },
      rustWrites: ['project-a:payload'],
      bunWrites: [
        'unrelated:other:',
        'testCoverageRecommendations:project-a:other:other-key:',
        'testCoverageRecommendations:project-b:scoped:project-c',
      ],
    })
    await expect(run({ enabled: true, writesEnabled: false })).resolves.toMatchObject({ rustWrites: [], bunWrites: expect.any(Array) })
    await expect(run({ enabled: false, writesEnabled: true })).resolves.toMatchObject({ rustWrites: [], bunWrites: expect.any(Array) })
    await expect(run({ enabled: true, writesEnabled: true, rustConfigured: false })).resolves.toMatchObject({ rustWrites: [], bunWrites: expect.any(Array) })
    await expect(run({ enabled: true, writesEnabled: true, extensionId: 'other-extension' })).resolves.toMatchObject({ rustWrites: [], bunWrites: expect.any(Array) })

    const calls: string[] = []
    const config = createTestConfig({ rustWritesEnabled: true, rustCoverageRecommendationWritesEnabled: true })
    const services = createTestServices({ config, services: {
      rustRuns: { setCoverageRecommendations: async () => { calls.push('rust'); throw new Error('ambiguous write') } } as never,
      settings: {
        get: async () => null,
        set: async () => { calls.push('bun') },
      } as never,
    } })
    const failingExtension = {
      manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
      registerServices: async ({ core }: { core: { compatibilitySettings: { set(key: string, value: string): Promise<void> } } }) => {
        await core.compatibilitySettings.set('testCoverageRecommendations:project-a', 'payload')
      },
    }
    await expect(initializeBackendExtensions(config, services, [failingExtension as never])).rejects.toThrow('ambiguous write')
    expect(calls).toEqual(['rust'])
  })

  test('routes only exact Enterprise coverage inventory writes through Rust behind both write gates', async () => {
    const run = async (enabled: boolean, writesEnabled: boolean) => {
      const rustWrites: string[] = []
      const bunWrites: string[] = []
      const config = createTestConfig({
        rustWritesEnabled: writesEnabled,
        rustCoverageInventoryWritesEnabled: enabled,
      })
      const services = createTestServices({ config, services: {
        rustRuns: { setCoverageInventory: async (projectId: string, value: string) => { rustWrites.push(`${projectId}:${value}`) } } as never,
        settings: {
          get: async () => null,
          set: async (key: string, value: string, projectId?: string) => bunWrites.push(`${key}:${value}:${projectId ?? ''}`),
        } as never,
      } })
      const extension = {
        manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { compatibilitySettings: {
          set(key: string, value: string, projectId?: string): Promise<void>
        } } }) => {
          await core.compatibilitySettings.set('testCoverageInventory:project-a', 'inventory')
          await core.compatibilitySettings.set('testCoverageInventory:project-b', 'scoped', 'project-c')
          await core.compatibilitySettings.set('testCoverageInventory:project-a:other', 'other-key')
          await core.compatibilitySettings.set('unrelated', 'other')
          return { ok: true }
        },
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustWrites, bunWrites }
    }

    await expect(run(true, true)).resolves.toEqual({
      values: { ok: true },
      rustWrites: ['project-a:inventory'],
      bunWrites: [
        'testCoverageInventory:project-b:scoped:project-c',
        'testCoverageInventory:project-a:other:other-key:',
        'unrelated:other:',
      ],
    })
    await expect(run(false, true)).resolves.toMatchObject({ rustWrites: [], bunWrites: expect.any(Array) })
    await expect(run(true, false)).resolves.toMatchObject({ rustWrites: [], bunWrites: expect.any(Array) })
  })

  test('routes only the two exact project-scoped AI index catalog keys through Rust behind both write gates', async () => {
    const rustWrites: string[] = []
    const bunWrites: string[] = []
    const config = createTestConfig({ rustWritesEnabled: true, rustAiIndexCatalogWritesEnabled: true })
    const services = createTestServices({ config, services: {
      rustRuns: { trySetAiIndexCatalog: async (projectId: string, kind: string, value: string) => {
        rustWrites.push(`${projectId}:${kind}:${value}`)
        return value !== 'oversized'
      } } as never,
      settings: {
        get: async () => null,
        set: async (key: string, value: string, projectId?: string) => bunWrites.push(`${key}:${value}:${projectId ?? ''}`),
      } as never,
    } })
    const extension = {
      manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
      registerServices: async ({ core }: { core: { compatibilitySettings: {
        set(key: string, value: string, projectId?: string): Promise<void>
      } } }) => {
        await core.compatibilitySettings.set('aiAnalysisIndexCatalog', 'summary', 'project-a')
        await core.compatibilitySettings.set('aiAnalysisIndexCatalogFull', 'full', 'project-a')
        await core.compatibilitySettings.set('aiAnalysisIndexCatalog', 'global')
        await core.compatibilitySettings.set('aiAnalysisIndexCatalogFull', 'oversized', 'project-b')
        await core.compatibilitySettings.set('aiAnalysisIndexCatalogFull:other', 'unrelated')
        await core.compatibilitySettings.set('aiAnalysisIndexCatalog', 'invalid-project', 'bad:project')
        return { ok: true }
      },
    }
    const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
    expect(initialized?.services).toEqual({ ok: true })
    expect(rustWrites).toEqual([
      'project-a:summary:summary',
      'project-a:full:full',
      'project-b:full:oversized',
    ])
    expect(bunWrites).toEqual([
      'aiAnalysisIndexCatalog:global:',
      'aiAnalysisIndexCatalogFull:oversized:project-b',
      'aiAnalysisIndexCatalogFull:other:unrelated:',
      'aiAnalysisIndexCatalog:invalid-project:bad:project',
    ])
  })

  test('reads only exact project-scoped AI index catalog keys through Rust and preserves Bun fallback', async () => {
    const rustReads: string[] = []
    const bunReads: string[] = []
    const config = createTestConfig({ rustAiIndexCatalogReadsEnabled: true })
    const services = createTestServices({ config, services: {
      rustRuns: { getAiIndexCatalog: async (projectId: string, kind: string) => {
        rustReads.push(`${projectId}:${kind}`)
        return kind === 'summary' ? null : undefined
      } } as never,
      settings: {
        get: async (key: string, projectId?: string) => { bunReads.push(`${key}:${projectId ?? ''}`); return 'bun-value' },
        set: async () => undefined,
      } as never,
    } })
    const extension = {
      manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
      registerServices: async ({ core }: { core: { compatibilitySettings: { get(key: string, projectId?: string): Promise<string | null> } } }) => ({
        summary: await core.compatibilitySettings.get('aiAnalysisIndexCatalog', 'project-a'),
        full: await core.compatibilitySettings.get('aiAnalysisIndexCatalogFull', 'project-b'),
        global: await core.compatibilitySettings.get('aiAnalysisIndexCatalog'),
        unrelated: await core.compatibilitySettings.get('other', 'project-a'),
        invalidProject: await core.compatibilitySettings.get('aiAnalysisIndexCatalogFull', 'bad:project'),
      }),
    }
    const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
    expect(initialized?.services).toEqual({
      summary: null,
      full: 'bun-value',
      global: 'bun-value',
      unrelated: 'bun-value',
      invalidProject: 'bun-value',
    })
    expect(rustReads).toEqual(['project-a:summary', 'project-b:full'])
    expect(bunReads).toEqual([
      'aiAnalysisIndexCatalogFull:project-b',
      'aiAnalysisIndexCatalog:',
      'other:project-a',
      'aiAnalysisIndexCatalogFull:bad:project',
    ])
  })

  test('keeps AI index catalog reads on Bun unless the read gate is enabled', async () => {
    const rustReads: string[] = []
    const bunReads: string[] = []
    const config = createTestConfig({ rustAiIndexCatalogReadsEnabled: false })
    const services = createTestServices({ config, services: {
      rustRuns: { getAiIndexCatalog: async () => { rustReads.push('rust'); return 'rust-value' } } as never,
      settings: { get: async (key: string) => { bunReads.push(key); return 'bun-value' }, set: async () => undefined } as never,
    } })
    const extension = {
      manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
      registerServices: async ({ core }: { core: { compatibilitySettings: { get(key: string, projectId?: string): Promise<string | null> } } }) =>
        ({ value: await core.compatibilitySettings.get('aiAnalysisIndexCatalogFull', 'project-a') }),
    }
    const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
    expect(initialized?.services).toEqual({ value: 'bun-value' })
    expect(rustReads).toEqual([])
    expect(bunReads).toEqual(['aiAnalysisIndexCatalogFull'])
  })

  test('does not retry an ambiguous Rust AI index catalog write through Bun', async () => {
    const bunWrites: string[] = []
    const config = createTestConfig({ rustWritesEnabled: true, rustAiIndexCatalogWritesEnabled: true })
    const services = createTestServices({ config, services: {
      rustRuns: { trySetAiIndexCatalog: async () => { throw new Error('ambiguous catalog write') } } as never,
      settings: { get: async () => null, set: async (key: string) => bunWrites.push(key) } as never,
    } })
    const extension = {
      manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
      registerServices: async ({ core }: { core: { compatibilitySettings: { set(key: string, value: string, projectId?: string): Promise<void> } } }) => {
        await core.compatibilitySettings.set('aiAnalysisIndexCatalogFull', '{}', 'project-a')
      },
    }
    await expect(initializeBackendExtensions(config, services, [extension as never])).rejects.toThrow('ambiguous catalog write')
    expect(bunWrites).toEqual([])
  })

  test('exposes the atomic catalog-pair publisher only to first-party Enterprise AI', async () => {
    const calls: Array<{ projectId: string; summary: string; full: string }> = []
    const config = createTestConfig({ aiIndexCatalogAtomicPublishEnabled: true })
    const services = createTestServices({ config, services: {
      settings: {
        get: async () => null,
        set: async () => undefined,
        setAiIndexCatalogPair: async (projectId: string, summary: string, full: string) => { calls.push({ projectId, summary, full }) },
      } as never,
    } })
    const enterprise = {
      manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
      registerServices: async ({ core }: { core: { indexing?: { publishCatalogPair?: (projectId: string, summary: string, full: string) => Promise<void> } } }) => {
        if (!core.indexing?.publishCatalogPair) throw new Error('atomic catalog publisher missing')
        await core.indexing.publishCatalogPair('project-a', 'summary-a', 'full-a')
      },
    }
    await initializeBackendExtensions(config, services, [enterprise as never])
    expect(calls).toEqual([{ projectId: 'project-a', summary: 'summary-a', full: 'full-a' }])

    const community = {
      manifest: { id: 'community-example', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
      registerServices: async ({ core }: { core: { indexing?: { publishCatalogPair?: unknown } } }) => ({ hasPublisher: Boolean(core.indexing?.publishCatalogPair) }),
    }
    const [initialized] = await initializeBackendExtensions(config, services, [community as never])
    expect(initialized?.services).toEqual({ hasPublisher: false })
    expect(calls).toHaveLength(1)
  })

  test('atomic catalog publication is off by default and preserves both explicit Rust write gates', async () => {
    const atomicCalls: string[] = []
    const rustCalls: string[] = []
    const bunCalls: string[] = []
    const extension = {
      manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
      registerServices: async ({ core }: { core: { indexing?: { publishCatalogPair?: unknown }; compatibilitySettings: { set(key: string, value: string, projectId?: string): Promise<void> } } }) => {
        const hasPublisher = Boolean(core.indexing?.publishCatalogPair)
        await core.compatibilitySettings.set('aiAnalysisIndexCatalog', 'legacy', 'project-a')
        return { hasPublisher }
      },
    }
    const makeServices = (options: ReturnType<typeof createTestConfig>) => createTestServices({ config: options, services: {
      rustRuns: { trySetAiIndexCatalog: async () => { rustCalls.push('rust'); return true } } as never,
      settings: {
        get: async () => null,
        set: async () => { bunCalls.push('bun') },
        setAiIndexCatalogPair: async () => { atomicCalls.push('atomic') },
      } as never,
    } })

    const [defaultInitialized] = await initializeBackendExtensions(
      createTestConfig(), makeServices(createTestConfig()), [extension as never],
    )
    expect(defaultInitialized?.services).toEqual({ hasPublisher: false })
    expect(bunCalls).toEqual(['bun'])

    const gatedConfig = createTestConfig({ aiIndexCatalogAtomicPublishEnabled: true, rustWritesEnabled: true, rustAiIndexCatalogWritesEnabled: true })
    const [rustInitialized] = await initializeBackendExtensions(gatedConfig, makeServices(gatedConfig), [extension as never])
    expect(rustInitialized?.services).toEqual({ hasPublisher: false })
    expect(rustCalls).toEqual(['rust'])
    expect(atomicCalls).toEqual([])
  })

  test('keeps AI index catalog writes on Bun unless both write gates are enabled', async () => {
    for (const options of [
      { rustWritesEnabled: false, rustAiIndexCatalogWritesEnabled: true },
      { rustWritesEnabled: true, rustAiIndexCatalogWritesEnabled: false },
    ]) {
      const rustWrites: string[] = []
      const bunWrites: string[] = []
      const config = createTestConfig(options)
      const services = createTestServices({ config, services: {
        rustRuns: { trySetAiIndexCatalog: async () => { rustWrites.push('rust'); return true } } as never,
        settings: { get: async () => null, set: async (key: string) => { bunWrites.push(key) } } as never,
      } })
      const extension = {
        manifest: { id: 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { compatibilitySettings: { set(key: string, value: string, projectId?: string): Promise<void> } } }) => {
          await core.compatibilitySettings.set('aiAnalysisIndexCatalog', '{"generatedAt":"now"}', 'project-a')
        },
      }
      await initializeBackendExtensions(config, services, [extension as never])
      expect(rustWrites).toEqual([])
      expect(bunWrites).toEqual(['aiAnalysisIndexCatalog'])
    }
  })

  test('routes only the Enterprise KB generation job setting through Rust when enabled', async () => {
    const run = async (options: {
      enabled: boolean
      rustResult?: string | null
      rustConfigured?: boolean
      extensionId?: string
    }) => {
      const rustReads: string[] = []
      const bunReads: string[] = []
      const config = createTestConfig({ rustKbGenerationJobReadsEnabled: options.enabled })
      const services = createTestServices({ config, services: {
        rustRuns: options.rustConfigured === false ? undefined : {
          getKbGenerationJob: async (projectId: string) => { rustReads.push(projectId); return options.rustResult }
        } as never,
        settings: {
          get: async (key: string, projectId?: string) => {
            bunReads.push(projectId ? key + ':' + projectId : key)
            return 'bun:' + (projectId ? key + ':' + projectId : key)
          },
          set: async () => undefined,
        } as never,
      } })
      const extension = {
        manifest: { id: options.extensionId ?? 'enterprise-ai', version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { compatibilitySettings: { get(key: string, projectId?: string): Promise<string | null> } } }) => ({
          recommendations: await core.compatibilitySettings.get('aiKbGenerationJob:project-a'),
          projectScoped: await core.compatibilitySettings.get('aiKbGenerationJob:project-a', 'project-b'),
          unrelated: await core.compatibilitySettings.get('unrelated-secret-key'),
          otherRecommendations: await core.compatibilitySettings.get('aiKbGenerationJob:project-a:other'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustReads, bunReads }
    }

    const raw = JSON.stringify({ items: [{ id: 'recommendation-1', unitId: 'GET:/runs' }] })
    await expect(run({ enabled: true, rustResult: raw })).resolves.toEqual({
      values: {
        recommendations: raw,
        projectScoped: 'bun:aiKbGenerationJob:project-a:project-b',
        unrelated: 'bun:unrelated-secret-key',
        otherRecommendations: 'bun:aiKbGenerationJob:project-a:other',
      },
      rustReads: ['project-a'],
      bunReads: ['aiKbGenerationJob:project-a:project-b', 'unrelated-secret-key', 'aiKbGenerationJob:project-a:other'],
    })
    await expect(run({ enabled: true, rustResult: null })).resolves.toMatchObject({
      values: { recommendations: null },
      rustReads: ['project-a'],
    })
    await expect(run({ enabled: true, rustResult: undefined })).resolves.toMatchObject({
      values: { recommendations: 'bun:aiKbGenerationJob:project-a' },
      rustReads: ['project-a'],
    })
    await expect(run({ enabled: false, rustResult: raw })).resolves.toMatchObject({
      values: { recommendations: 'bun:aiKbGenerationJob:project-a' },
      rustReads: [],
    })
    await expect(run({ enabled: true, rustConfigured: false })).resolves.toMatchObject({
      values: { recommendations: 'bun:aiKbGenerationJob:project-a' },
      rustReads: [],
    })
    await expect(run({ enabled: true, rustResult: raw, extensionId: 'other-extension' })).resolves.toMatchObject({
      values: { recommendations: 'bun:aiKbGenerationJob:project-a' },
      rustReads: [],
    })
  })

  test('exposes the optional Rust coverage summary port only to opted-in Enterprise AI', async () => {
    const aggregate = {
      weightedCoverageSum: 1.2,
      riskWeightSum: 2,
      confidenceWeightedSum: 1.4,
      totalUnits: 2,
      coveredUnits: 1,
    }
    const run = async (enabled: boolean, extensionId = 'enterprise-ai') => {
      let rustCalls = 0
      const config = createTestConfig({ rustCoverageSummaryEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { getCoverageSummaryAggregate: async () => { rustCalls++; return aggregate } } as never,
      } })
      const extension = {
        manifest: { id: extensionId, version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { coverageSummary?: { aggregate(projectId: string): Promise<typeof aggregate | undefined> } } }) => ({
          hasPort: Boolean(core.coverageSummary),
          value: await core.coverageSummary?.aggregate('project-a'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustCalls }
    }

    await expect(run(true)).resolves.toEqual({ values: { hasPort: true, value: aggregate }, rustCalls: 1 })
    await expect(run(false)).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
    await expect(run(true, 'other-extension')).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
  })

  test('exposes the optional Rust coverage breakdown port only to opted-in Enterprise AI', async () => {
    const breakdown = [{ unitId: 'unit-a', displayName: 'Unit A', moduleKey: 'runs', effectiveCoverage: 0.3,
      riskWeight: 0.46, unitConfidence: 0.335, evidence: {
        codePresence: 0, indexedTestPresence: 0, testPresence: 1, executionFreshness: 0,
        executionStability: 0, assertionDepth: 0, incidentLink: 0,
      } }]
    const run = async (enabled: boolean, extensionId = 'enterprise-ai') => {
      let rustCalls = 0
      const config = createTestConfig({ rustCoverageBreakdownEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { getCoverageBreakdown: async () => { rustCalls++; return breakdown } } as never,
      } })
      const extension = {
        manifest: { id: extensionId, version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { coverageAnalysis?: { getBreakdown(projectId: string): Promise<typeof breakdown | undefined> } } }) => ({
          hasPort: Boolean(core.coverageAnalysis),
          value: await core.coverageAnalysis?.getBreakdown('project-a'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustCalls }
    }

    await expect(run(true)).resolves.toEqual({ values: { hasPort: true, value: breakdown }, rustCalls: 1 })
    await expect(run(false)).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
    await expect(run(true, 'other-extension')).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
  })

  test('exposes the optional Rust module coverage port only to opted-in Enterprise AI', async () => {
    const aggregates = [{ moduleKey: 'runs', coverageSum: 0.276, weightSum: 0.92, total: 2, covered: 0, confidenceSum: 0.67 }]
    const run = async (enabled: boolean, extensionId = 'enterprise-ai') => {
      let rustCalls = 0
      const config = createTestConfig({ rustCoverageModuleBreakdownEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { getCoverageModuleAggregates: async () => { rustCalls++; return aggregates } } as never,
      } })
      const extension = {
        manifest: { id: extensionId, version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { coverageAnalysis?: { getModuleAggregates?(projectId: string): Promise<typeof aggregates | undefined> } } }) => ({
          hasPort: Boolean(core.coverageAnalysis),
          value: await core.coverageAnalysis?.getModuleAggregates?.('project-a'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustCalls }
    }

    await expect(run(true)).resolves.toEqual({ values: { hasPort: true, value: aggregates }, rustCalls: 1 })
    await expect(run(false)).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
    await expect(run(true, 'other-extension')).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
  })

  test('exposes the optional Rust coverage gaps port only to opted-in Enterprise AI', async () => {
    const gaps = [{ unitId: 'a', displayName: 'A', moduleKey: 'runs', effectiveCoverage: 0.3, riskWeight: 0.46,
      priority: 'medium' as const, reason: 'Tests exist but not recently executed' }]
    const run = async (enabled: boolean, extensionId = 'enterprise-ai') => {
      let rustCalls = 0
      const config = createTestConfig({ rustCoverageGapsEnabled: enabled })
      const services = createTestServices({ config, services: {
        rustRuns: { getCoverageGaps: async () => { rustCalls++; return gaps } } as never,
      } })
      const extension = {
        manifest: { id: extensionId, version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { coverageAnalysis?: { getGaps?(projectId: string): Promise<typeof gaps | undefined> } } }) => ({
          hasPort: Boolean(core.coverageAnalysis),
          value: await core.coverageAnalysis?.getGaps?.('project-a'),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustCalls }
    }

    await expect(run(true)).resolves.toEqual({ values: { hasPort: true, value: gaps }, rustCalls: 1 })
    await expect(run(false)).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
    await expect(run(true, 'other-extension')).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
  })

  test('exposes Rust inventory rebuild only when both write gates are enabled for Enterprise AI', async () => {
    const inventory = { projectId: 'project-a', indexedTestFiles: 0, totalUnits: 0, units: [], generatedAt: '2026-12-19T00:00:00.000Z' }
    const run = async (writesEnabled: boolean, rebuildEnabled: boolean, extensionId = 'enterprise-ai') => {
      let rustCalls = 0
      const config = createTestConfig({ rustWritesEnabled: writesEnabled, rustCoverageInventoryRebuildEnabled: rebuildEnabled })
      const services = createTestServices({ config, services: {
        rustRuns: { rebuildCoverageInventory: async () => { rustCalls++; return inventory } } as never,
      } })
      const extension = {
        manifest: { id: extensionId, version: '0.2.40', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async ({ core }: { core: { coverageAnalysis?: { rebuildInventory?(): Promise<typeof inventory> } } }) => ({
          hasPort: Boolean(core.coverageAnalysis?.rebuildInventory),
          value: await core.coverageAnalysis?.rebuildInventory?.(),
        }),
      }
      const [initialized] = await initializeBackendExtensions(config, services, [extension as never])
      return { values: initialized?.services, rustCalls }
    }

    await expect(run(true, true)).resolves.toEqual({ values: { hasPort: true, value: inventory }, rustCalls: 1 })
    await expect(run(false, true)).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
    await expect(run(true, false)).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
    await expect(run(true, true, 'other-extension')).resolves.toEqual({ values: { hasPort: false, value: undefined }, rustCalls: 0 })
  })

  test('uses an empty extension set when no manifest is configured', async () => {
    await expect(loadBackendExtensions(configFor())).resolves.toEqual([])
  })

  test('does not compose Enterprise AI or KB routes in Community mode', async () => {
    const config = createTestConfig()
    const services = createTestServices({ config })
    const app = createApp(config, services, [])
    const response = await app.handle(new Request('http://localhost/api/v1/ai-analysis/failures/stored/result-1', {
      headers: { authorization: 'Bearer test-token' },
    }))
    expect(response.status).toBe(404)
    const llmResponse = await app.handle(new Request('http://localhost/api/v1/ai/llm/test-connections', {
      headers: { authorization: 'Bearer test-token' },
    }))
    expect(llmResponse.status).toBe(404)
    const kbResponse = await app.handle(new Request('http://localhost/api/v1/projects/project-1/kb/articles', {
      headers: { authorization: 'Bearer test-token' },
    }))
    expect(kbResponse.status).toBe(404)
  })

  test('loads an explicit compatible first-party descriptor', async () => {
    mkdirSync(tmpRoot, { recursive: true })
    const modulePath = join(tmpRoot, 'sample.mjs')
    const manifestPath = join(tmpRoot, 'extensions.json')
    writeFileSync(modulePath, `export const extension = { manifest: { id: 'sample', version: '1.0.0', sdkApiVersion: 1, requiresCore: '*' } };`)
    writeFileSync(manifestPath, JSON.stringify({
      schemaVersion: 1,
      extensions: [{ id: 'sample', version: '1.0.0', module: './sample.mjs', sdkApiVersion: 1, requiresCore: '*' }],
    }))

    const extensions = await loadBackendExtensions(configFor(manifestPath))
    expect(extensions).toHaveLength(1)
    expect(extensions[0]?.manifest.id).toBe('sample')
  })

  test('applies the operator private-origin policy to extension network requests', async () => {
    mkdirSync(tmpRoot, { recursive: true })
    const manifestPath = join(tmpRoot, 'extensions.json')
    writeFileSync(join(tmpRoot, 'local-network.mjs'), `export const extension = {
      manifest: { id: 'local-network', version: '1.0.0', sdkApiVersion: 1, requiresCore: '*' },
      registerServices: async ({ core }) => ({ endpoint: await core.network.assertSafeOutboundUrl('http://127.0.0.1:1234/v1/chat/completions') }),
    };`)
    writeFileSync(manifestPath, JSON.stringify({ schemaVersion: 1, extensions: [
      { id: 'local-network', version: '1.0.0', module: './local-network.mjs', sdkApiVersion: 1, requiresCore: '*' },
    ] }))
    const config = createTestConfig({ extensionsManifestPath: manifestPath, extensionsRoot: tmpRoot, outboundAllowedHosts: ['127.0.0.1'] })
    const services = createTestServices({ config })
    const loaded = await loadBackendExtensions(config)
    await expect(initializeBackendExtensions(config, services, loaded)).rejects.toThrow('private or reserved')
    config.outboundPrivateAllowedOrigins = ['http://127.0.0.1:1234']
    const initialized = await initializeBackendExtensions(config, services, loaded)
    expect(initialized[0]?.services.endpoint).toBe('http://127.0.0.1:1234/v1/chat/completions')
  })

  test('loads a UTF-8 BOM-prefixed manifest', async () => {
    mkdirSync(tmpRoot, { recursive: true })
    const modulePath = join(tmpRoot, 'bom-sample.mjs')
    const manifestPath = join(tmpRoot, 'extensions.json')
    writeFileSync(modulePath, `export const extension = { manifest: { id: 'sample', version: '1.0.0', sdkApiVersion: 1, requiresCore: '*' } };`)
    writeFileSync(manifestPath, `\uFEFF${JSON.stringify({
      schemaVersion: 1,
      extensions: [{ id: 'sample', version: '1.0.0', module: './bom-sample.mjs', sdkApiVersion: 1, requiresCore: '*' }],
    })}`)

    await expect(loadBackendExtensions(configFor(manifestPath))).resolves.toHaveLength(1)
  })

  test('rejects a module that escapes the configured extension root', async () => {
    mkdirSync(tmpRoot, { recursive: true })
    const manifestPath = join(tmpRoot, 'extensions.json')
    writeFileSync(manifestPath, JSON.stringify({
      schemaVersion: 1,
      extensions: [{ id: 'sample', version: '1.0.0', module: '../outside.mjs', sdkApiVersion: 1, requiresCore: '*' }],
    }))

    await expect(loadBackendExtensions(configFor(manifestPath))).rejects.toThrow('escapes configured extension root')
  })

  test('registers extension services and routes without changing Core route composition', async () => {
    mkdirSync(tmpRoot, { recursive: true })
    const modulePath = join(tmpRoot, 'routes-sample.mjs')
    const manifestPath = join(tmpRoot, 'extensions.json')
    writeFileSync(modulePath, `
      export const extension = {
        manifest: { id: 'sample', version: '1.0.0', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: async () => ({ message: 'extension-ready' }),
        registerRoutes: ({ services }) => (app) => app.get('/extensions/sample/health', () => services.message),
      };
    `)
    writeFileSync(manifestPath, JSON.stringify({
      schemaVersion: 1,
      extensions: [{ id: 'sample', version: '1.0.0', module: './routes-sample.mjs', sdkApiVersion: 1, requiresCore: '*' }],
    }))

    const config = createTestConfig({ extensionsManifestPath: manifestPath, extensionsRoot: tmpRoot })
    const services = createTestServices({ config })
    const loaded = await loadBackendExtensions(config)
    const initialized = await initializeBackendExtensions(config, services, loaded)
    const app = createApp(config, services, initialized)
    const response = await app.handle(new Request('http://localhost/extensions/sample/health'))
    const body = await response.text()

    if (response.status !== 200) throw new Error(body)
    expect(body).toBe('extension-ready')
  })

  test('runs the reference diagnostics extension from an explicit manifest', async () => {
    const samplesRoot = resolve(import.meta.dir, '../extensions/samples')
    const manifestPath = join(samplesRoot, 'diagnostics-sample.manifest.json')
    const config = createTestConfig({ extensionsManifestPath: manifestPath, extensionsRoot: samplesRoot })
    const services = createTestServices({
      config,
      services: {
        entitlements: {
          has: async () => false,
          assert: async () => undefined,
        },
      } as never,
    })
    const loaded = await loadBackendExtensions(config)
    const initialized = await initializeBackendExtensions(config, services, loaded)
    const app = createApp(config, services, initialized)

    const health = await app.handle(new Request('http://localhost/extensions/diagnostics-sample/health'))
    const protectedAction = await app.handle(new Request('http://localhost/extensions/diagnostics-sample/protected-action', { method: 'POST' }))

    expect(health.status).toBe(200)
    await expect(health.json()).resolves.toMatchObject({
      extension: 'diagnostics-sample',
      entitlementAvailable: false,
      status: 'healthy',
    })
    expect(protectedAction.status).toBe(200)
    expect(services.extensionServices.get('diagnostics-sample', 'getStatus')).toBeFunction()

    const editionExtensions = await app.handle(new Request('http://localhost/api/v1/edition/extensions', {
      headers: { authorization: 'Bearer test-token' },
    }))
    expect(editionExtensions.status).toBe(200)
    await expect(editionExtensions.json()).resolves.toMatchObject({
      data: [{
        id: 'diagnostics-sample',
        entitled: false,
        status: 'blocked',
      }],
    })

    await expect(getBackendExtensionStatuses(initialized)).resolves.toEqual([{
      id: 'diagnostics-sample',
      version: '1.0.0',
      displayName: 'Diagnostics sample',
      requiredEntitlements: ['diagnostics.sample'],
      entitled: false,
      status: 'blocked',
      message: 'The extension is installed but required entitlements are unavailable.',
    }])
  })

  test('unregisters extension services when an extension stop hook fails', async () => {
    mkdirSync(tmpRoot, { recursive: true })
    const modulePath = join(tmpRoot, 'failing-stop.mjs')
    const manifestPath = join(tmpRoot, 'extensions.json')
    writeFileSync(modulePath, `
      export const extension = {
        manifest: { id: 'failing-stop', version: '1.0.0', sdkApiVersion: 1, requiresCore: '*' },
        registerServices: () => ({ value: 'registered' }),
        stop: async () => { throw new Error('expected stop failure'); },
      };
    `)
    writeFileSync(manifestPath, JSON.stringify({
      schemaVersion: 1,
      extensions: [{ id: 'failing-stop', version: '1.0.0', module: './failing-stop.mjs', sdkApiVersion: 1, requiresCore: '*' }],
    }))

    const config = createTestConfig({ extensionsManifestPath: manifestPath, extensionsRoot: tmpRoot })
    const services = createTestServices({ config })
    const initialized = await initializeBackendExtensions(config, services, await loadBackendExtensions(config))

    await expect(stopBackendExtensions(initialized)).rejects.toThrow('expected stop failure')
    expect(services.extensionServices.listExtensionIds()).toEqual([])
  })

})
