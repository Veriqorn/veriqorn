/**
 * Turns the stored AI settings into form state and back.
 *
 * The server never returns a credential, only `<field>Configured`. Leaving the
 * field out of a save keeps the stored credential as long as the entry still
 * names the same destination, and `null` removes it.
 */
import { isRecord } from '@/lib/api'

import { asRecords, asText } from './api'

/* Language model ----------------------------------------------------------- */

export const llmProviders = [
  { label: 'OpenAI', value: 'openai' },
  { label: 'Anthropic', value: 'anthropic' },
  { label: 'Azure OpenAI', value: 'azure' },
  { label: 'Ollama (local)', value: 'ollama' },
  { label: 'LM Studio (local)', value: 'lmstudio' },
  { label: 'Custom (OpenAI compatible)', value: 'custom' },
] as const

export type LlmProvider = (typeof llmProviders)[number]['value']

export const reasoningEfforts = ['none', 'low', 'medium', 'high', 'xhigh'] as const

export const supportsReasoningEffort = (provider: LlmProvider) =>
  provider === 'lmstudio' || provider === 'ollama' || provider === 'custom'

export const requiresEndpoint = (provider: LlmProvider) => provider === 'custom' || provider === 'azure'

export const endpointPlaceholder: Record<LlmProvider, string> = {
  anthropic: 'https://api.anthropic.com',
  azure: 'https://your-resource.openai.azure.com',
  custom: 'https://llm.example.com/v1',
  lmstudio: 'http://host.docker.internal:1234',
  ollama: 'http://host.docker.internal:11434',
  openai: 'https://api.openai.com/v1',
}

export interface LlmForm {
  apiKey: string
  endpointUrl: string
  hasApiKey: boolean
  model: string
  provider: LlmProvider
  reasoningEffort: string
  removeApiKey: boolean
}

export function toLlmForm(value: unknown): LlmForm {
  const data = isRecord(value) ? value : {}
  const endpointUrl = asText(data.endpointUrl) || asText(data.baseUrl)
  let provider = asText(data.provider).trim().toLowerCase()
  if (provider === 'local') provider = endpointUrl.includes('1234') ? 'lmstudio' : 'ollama'
  return {
    apiKey: '',
    endpointUrl,
    hasApiKey: data.apiKeyConfigured === true,
    model: asText(data.model),
    provider: llmProviders.some((entry) => entry.value === provider) ? (provider as LlmProvider) : 'openai',
    reasoningEffort: asText(data.reasoningEffort),
    removeApiKey: false,
  }
}

export function toLlmPayload(form: LlmForm) {
  return {
    apiKey: form.removeApiKey ? null : form.apiKey.trim() || undefined,
    endpointUrl: form.endpointUrl.trim(),
    model: form.model.trim(),
    provider: form.provider,
    reasoningEffort:
      supportsReasoningEffort(form.provider) && form.reasoningEffort ? form.reasoningEffort : undefined,
  }
}

/** True when the stored connection is complete enough for the server to use it. */
export const isLlmConfigured = (value: unknown) =>
  isRecord(value) && Boolean(asText(value.provider).trim()) && Boolean(asText(value.model).trim())

/* Repositories ------------------------------------------------------------- */

export const repositorySources = [
  { label: 'Local folder', value: 'local' },
  { label: 'GitHub', value: 'github' },
  { label: 'GitLab', value: 'gitlab' },
  { label: 'Bitbucket', value: 'bitbucket' },
  { label: 'Azure DevOps', value: 'azure-devops' },
  { label: 'Git URL', value: 'network' },
] as const

export type RepositorySource = (typeof repositorySources)[number]['value']
export type RepositoryAuth = 'basic' | 'none' | 'token'

export interface RepositoryForm {
  authType: RepositoryAuth
  authUsername: string
  branch: string
  hasSecret: boolean
  id: string
  /** Identifies the row in the form; the ID can be edited. */
  key: string
  location: string
  secret: string
  source: RepositorySource
  /** The stored entry, so that fields without a control survive a save. */
  stored: Record<string, unknown>
}

const inferSource = (url: string): RepositorySource => {
  const value = url.toLowerCase()
  if (value.includes('github.com')) return 'github'
  if (value.includes('gitlab.com')) return 'gitlab'
  if (value.includes('bitbucket.org')) return 'bitbucket'
  if (value.includes('dev.azure.com') || value.includes('visualstudio.com')) return 'azure-devops'
  return /^(https?:\/\/|ssh:\/\/|git@)/.test(value) ? 'network' : 'local'
}

export function toRepositoryForms(value: unknown): RepositoryForm[] {
  return asRecords(value).map((entry, index) => {
    const url = asText(entry.url).trim()
    const localPath = asText(entry.localPath).trim()
    const stored = asText(entry.sourceType).trim().toLowerCase()
    const source = repositorySources.some((option) => option.value === stored)
      ? (stored as RepositorySource)
      : localPath
        ? 'local'
        : inferSource(url)
    const authType = entry.authType === 'token' || entry.authType === 'basic' ? entry.authType : 'none'
    return {
      authType,
      authUsername: asText(entry.authUsername),
      branch: asText(entry.branch),
      hasSecret:
        authType === 'token' ? entry.authTokenConfigured === true : authType === 'basic' && entry.authPasswordConfigured === true,
      id: asText(entry.id),
      key: `${index}:${asText(entry.id)}`,
      location: source === 'local' ? localPath || url : url,
      secret: '',
      source,
      stored: entry,
    }
  })
}

export function toRepositoryEntry(form: RepositoryForm): Record<string, unknown> {
  const {
    authPassword: _password,
    authPasswordConfigured: hadPassword,
    authToken: _token,
    authTokenConfigured: hadToken,
    authType: _type,
    authUsername: _user,
    branch: _branch,
    id: _id,
    localPath: _path,
    sourceType: _source,
    url: _url,
    ...kept
  } = form.stored
  const entry: Record<string, unknown> = {
    ...kept,
    id: form.id.trim(),
    sourceType: form.source,
  }
  if (form.branch.trim()) entry.branch = form.branch.trim()
  if (form.source === 'local') {
    entry.localPath = form.location.trim()
  } else {
    entry.url = form.location.trim()
    entry.authType = form.authType
    if (form.authType !== 'none' && form.authUsername.trim()) entry.authUsername = form.authUsername.trim()
    if (form.authType === 'token' && form.secret) entry.authToken = form.secret
    if (form.authType === 'basic' && form.secret) entry.authPassword = form.secret
  }
  const usesToken = form.source !== 'local' && form.authType === 'token'
  const usesPassword = form.source !== 'local' && form.authType === 'basic'
  if (hadToken && !usesToken) entry.authToken = null
  if (hadPassword && !usesPassword) entry.authPassword = null
  return entry
}

export function emptyRepository(existing: RepositoryForm[]): RepositoryForm {
  let number = existing.length + 1
  while (existing.some((repository) => repository.id === `repo-${number}`)) number += 1
  return {
    authType: 'none',
    authUsername: '',
    branch: '',
    hasSecret: false,
    id: `repo-${number}`,
    key: `new:${number}:${Date.now()}`,
    location: '',
    secret: '',
    source: 'local',
    stored: {},
  }
}

export function repositoryProblem(repositories: RepositoryForm[]): string {
  const ids = new Set<string>()
  for (const repository of repositories) {
    const id = repository.id.trim()
    if (!id) return 'Every repository needs a repository ID.'
    if (ids.has(id)) return `Repository ID "${id}" is used twice.`
    ids.add(id)
    if (!repository.location.trim()) {
      return `Repository "${id}" needs a ${repository.source === 'local' ? 'local path' : 'repository URL'}.`
    }
  }
  return ''
}

/* Evidence connectors ------------------------------------------------------ */

export type ConnectorType = 'grafana' | 'kibana' | 'sentry'

export interface ConnectorForm {
  enabled: boolean
  hasToken: boolean
  id: string
  name: string
  query: string
  stored: Record<string, unknown>
  token: string
  type: ConnectorType
  url: string
}

export function toConnectorForms(value: unknown): ConnectorForm[] {
  // A list, or the `{ connectors: [...] }` form of an older setting.
  const list = Array.isArray(value) ? value : isRecord(value) ? value.connectors : []
  return asRecords(list).map((entry, index) => ({
    enabled: entry.enabled !== false,
    hasToken: entry.authTokenConfigured === true || entry.apiKeyConfigured === true,
    id: asText(entry.id) || `connector-${index + 1}`,
    name: asText(entry.name) || `Connector ${index + 1}`,
    query: asText(entry.query),
    stored: entry,
    token: '',
    type: entry.type === 'grafana' || entry.type === 'kibana' ? entry.type : 'sentry',
    url: asText(entry.url) || asText(entry.endpointUrl),
  }))
}

export function toConnectorEntry(form: ConnectorForm): Record<string, unknown> {
  const {
    apiKeyConfigured: _key,
    authToken: _token,
    authTokenConfigured: _configured,
    baseUrl: _base,
    endpointUrl: _endpoint,
    ...kept
  } = form.stored
  return {
    ...kept,
    ...(form.token ? { authToken: form.token } : {}),
    enabled: form.enabled,
    id: form.id,
    name: form.name.trim(),
    query: form.query.trim(),
    type: form.type,
    url: form.url.trim(),
  }
}
