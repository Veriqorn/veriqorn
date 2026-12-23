import type { ApiClient } from '@/lib/api'
import { isApiError, isRecord, unwrapApiData } from '@/lib/api'

export const errorMessage = (error: unknown, fallback: string) =>
  error instanceof Error && error.message ? error.message : fallback

export const asText = (value: unknown) => (typeof value === 'string' ? value : '')
export const asNumber = (value: unknown) =>
  typeof value === 'number' && Number.isFinite(value) ? value : 0
export const asRecords = (value: unknown) => (Array.isArray(value) ? value.filter(isRecord) : [])
export const asTexts = (value: unknown) =>
  Array.isArray(value) ? value.filter((entry): entry is string => typeof entry === 'string') : []

export const getData = async (apiClient: ApiClient, path: string): Promise<unknown> =>
  unwrapApiData(await apiClient.get<unknown>(path))

export const postData = async (apiClient: ApiClient, path: string, body: unknown = {}): Promise<unknown> =>
  unwrapApiData(await apiClient.post<unknown>(path, body))

const settingPath = (key: string, projectId?: string) =>
  `/api/v1/settings/${key}${projectId ? `?projectId=${encodeURIComponent(projectId)}` : ''}`

/** The value of a stored setting, or `null` when nobody has saved it yet. */
export async function readSetting(apiClient: ApiClient, key: string, projectId?: string): Promise<unknown> {
  try {
    const data = await getData(apiClient, settingPath(key, projectId))
    return isRecord(data) ? (data.value ?? null) : null
  } catch (error) {
    if (isApiError(error) && error.status === 404) return null
    throw error
  }
}

export const writeSetting = (apiClient: ApiClient, key: string, value: unknown, projectId?: string) =>
  apiClient.put<unknown>(settingPath(key, projectId), { value })

/* -------------------------------------------------------------------------- */
/* Indexing                                                                    */
/* -------------------------------------------------------------------------- */

export interface IndexJob {
  catalogChunks: number
  finishedAt: string
  id: string
  message: string
  progress: { current: number; currentRepository: string; phase: string; total: number }
  projectId: string
  startedAt: string
  status: 'completed' | 'failed' | 'queued' | 'running'
}

export function parseIndexJob(value: unknown): IndexJob | null {
  if (!isRecord(value) || !asText(value.id)) return null
  const progress = isRecord(value.progress) ? value.progress : {}
  const status = asText(value.status)
  return {
    catalogChunks: asNumber(value.catalogChunks),
    finishedAt: asText(value.finishedAt),
    id: asText(value.id),
    message: asText(value.message),
    progress: {
      current: asNumber(progress.current),
      currentRepository: asText(progress.currentRepository),
      phase: asText(progress.phase),
      total: asNumber(progress.total),
    },
    projectId: asText(value.projectId),
    startedAt: asText(value.startedAt),
    status: status === 'completed' || status === 'failed' || status === 'running' ? status : 'queued',
  }
}

export const parseIndexJobs = (value: unknown): IndexJob[] =>
  asRecords(value).flatMap((entry) => parseIndexJob(entry) ?? [])

export const isJobActive = (job: IndexJob | null | undefined) =>
  job?.status === 'queued' || job?.status === 'running'

export const percentOf = (current: number, total: number) =>
  total > 0 ? Math.max(0, Math.min(100, Math.round((current / total) * 100))) : 0

export interface IndexCatalog {
  chunkCount: number
  files: string[]
  generatedAt: string
  repositoryIds: string[]
}

export function parseIndexCatalog(value: unknown): IndexCatalog {
  const data = isRecord(value) ? value : {}
  return {
    chunkCount: asNumber(data.chunkCount),
    files: asTexts(data.files),
    generatedAt: asText(data.generatedAt),
    repositoryIds: asTexts(data.repositoryIds),
  }
}

/* -------------------------------------------------------------------------- */
/* Failure analysis and follow-up chat                                         */
/* -------------------------------------------------------------------------- */

export interface AnalysisEvidence {
  relevanceScore: number
  snippet: string
  source: string
  title: string
  uri: string
}

export interface FailureAnalysis {
  confidence: number
  evidence: AnalysisEvidence[]
  generatedAt: string
  likelyRootCauses: string[]
  model: string
  summary: string
  warnings: string[]
}

export function parseFailureAnalysis(value: unknown): FailureAnalysis | null {
  if (!isRecord(value) || typeof value.summary !== 'string') return null
  return {
    confidence: asNumber(value.confidence),
    evidence: asRecords(value.evidence).map((entry) => ({
      relevanceScore: asNumber(entry.relevanceScore),
      snippet: asText(entry.snippet),
      source: asText(entry.source),
      title: asText(entry.title) || 'Untitled evidence',
      uri: asText(entry.uri),
    })),
    generatedAt: asText(value.generatedAt),
    likelyRootCauses: asTexts(value.likelyRootCauses),
    model: asText(value.model) || 'unknown',
    summary: value.summary.replace(/```json\n?|\n?```/g, '').trim(),
    warnings: asTexts(value.warnings),
  }
}

export interface AnalysisMessage {
  authorName: string
  content: string
  createdAt: string
  id: number
  role: 'assistant' | 'user'
}

export const parseAnalysisMessages = (value: unknown): AnalysisMessage[] =>
  asRecords(value)
    .map((entry) => ({
      authorName: asText(entry.authorName),
      content: asText(entry.content),
      createdAt: asText(entry.createdAt),
      id: asNumber(entry.id),
      role: entry.role === 'assistant' ? ('assistant' as const) : ('user' as const),
    }))
    .filter((message) => message.id > 0 && message.content.trim())
