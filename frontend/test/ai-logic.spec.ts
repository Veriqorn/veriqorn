import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'

import { Markdown } from '@/components/ai/markdown'
import { parseFailureAnalysis, parseIndexJobs, percentOf, readSetting } from '@/features/ai/api'
import { type ChatStreamEvent, createChatEventParser, readChatStream } from '@/features/ai/chat-stream'
import {
  isLlmConfigured,
  repositoryProblem,
  toConnectorEntry,
  toConnectorForms,
  toLlmForm,
  toLlmPayload,
  toRepositoryEntry,
  toRepositoryForms,
} from '@/features/ai/settings-forms'
import { excerpt } from '@/routes/project-knowledge-base'
import { createApiClient } from '@/lib/api'

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { headers: { 'content-type': 'application/json' }, status })

describe('AI settings forms', () => {
  it('keeps a saved API key unless it is replaced or removed', () => {
    const form = toLlmForm({ apiKeyConfigured: true, model: 'm', provider: 'openai' })

    expect(form.hasApiKey).toBe(true)
    expect(JSON.parse(JSON.stringify(toLlmPayload(form)))).not.toHaveProperty('apiKey')
    expect(toLlmPayload({ ...form, apiKey: ' synthetic-key ' }).apiKey).toBe('synthetic-key')
    expect(toLlmPayload({ ...form, removeApiKey: true }).apiKey).toBeNull()
  })

  it('sends a reasoning effort only to providers that take one', () => {
    const form = toLlmForm({ model: 'm', provider: 'lmstudio', reasoningEffort: 'low' })

    expect(toLlmPayload(form).reasoningEffort).toBe('low')
    expect(toLlmPayload({ ...form, provider: 'openai' }).reasoningEffort).toBeUndefined()
    expect(isLlmConfigured(null)).toBe(false)
    expect(isLlmConfigured({ model: 'm', provider: 'openai' })).toBe(true)
  })

  it('keeps the fields of a repository that have no control', () => {
    const [form] = toRepositoryForms([
      { excludeDirs: ['fixtures'], id: 'app', includeExtensions: ['ts'], localPath: '/repositories/app' },
    ])

    expect(form).toMatchObject({ location: '/repositories/app', source: 'local' })
    expect(toRepositoryEntry(form!)).toEqual({
      excludeDirs: ['fixtures'],
      id: 'app',
      includeExtensions: ['ts'],
      localPath: '/repositories/app',
      sourceType: 'local',
    })
  })

  it('keeps a saved repository token by leaving it out and removes it with null', () => {
    const [form] = toRepositoryForms([
      { authTokenConfigured: true, authType: 'token', id: 'web', url: 'https://github.com/example/web.git' },
    ])

    expect(form).toMatchObject({ hasSecret: true, source: 'github' })
    const kept = toRepositoryEntry(form!)
    expect(kept).not.toHaveProperty('authToken')
    expect(kept).not.toHaveProperty('authTokenConfigured')
    expect(toRepositoryEntry({ ...form!, authType: 'none' }).authToken).toBeNull()
    expect(toRepositoryEntry({ ...form!, source: 'local' }).authToken).toBeNull()
  })

  it('names what is missing in the repository list', () => {
    const [form] = toRepositoryForms([{ id: 'app', localPath: '/repositories/app' }])

    expect(repositoryProblem([form!])).toBe('')
    expect(repositoryProblem([form!, form!])).toContain('used twice')
    expect(repositoryProblem([{ ...form!, location: ' ' }])).toContain('local path')
    expect(repositoryProblem([{ ...form!, id: '' }])).toContain('repository ID')
  })

  it('saves a connector without the marks of the stored token', () => {
    const [form] = toConnectorForms([
      { authTokenConfigured: true, endpointUrl: 'https://sentry.example.test', id: 'c1', type: 'sentry' },
    ])

    expect(form).toMatchObject({ hasToken: true, url: 'https://sentry.example.test' })
    const entry = toConnectorEntry(form!)
    expect(entry).toMatchObject({ enabled: true, url: 'https://sentry.example.test' })
    expect(entry).not.toHaveProperty('authToken')
    expect(entry).not.toHaveProperty('authTokenConfigured')
    expect(entry).not.toHaveProperty('endpointUrl')
  })
})

describe('AI responses', () => {
  it('treats a setting that was never saved as empty and passes other failures on', async () => {
    vi.stubGlobal(
      'fetch',
      vi.fn(async (url: string) =>
        url.endsWith('aiConnectors')
          ? json({ error: { message: 'Setting not found' } }, 404)
          : json({ error: { message: 'Administrator role required' } }, 403),
      ),
    )
    const client = createApiClient({ baseUrl: 'http://api.test' })

    await expect(readSetting(client, 'aiConnectors')).resolves.toBeNull()
    await expect(readSetting(client, 'aiLlmConnection')).rejects.toThrow('Administrator role required')
    vi.unstubAllGlobals()
  })

  it('reads jobs and analyses defensively', () => {
    expect(parseIndexJobs([{ id: 'j1', status: 'running' }, {}])).toHaveLength(1)
    expect(percentOf(1, 4)).toBe(25)
    expect(percentOf(1, 0)).toBe(0)
    expect(parseFailureAnalysis({})).toBeNull()
    expect(parseFailureAnalysis({ summary: '```json\nbroken\n```' })?.summary).toBe('broken')
  })

  it('reads chat events split at any place', () => {
    const events: ChatStreamEvent[] = []
    const push = createChatEventParser((event) => events.push(event))
    const stream =
      ': ping\r\n\r\ndata: {"type":"chunk","content":"Hel"}\r\n\r\ndata: broken\n\ndata: {"type":"chunk","content":"lo"}\n\ndata: {"type":"done"}\n\n'
    for (const character of stream) push(character)

    expect(events).toEqual([
      { content: 'Hel', type: 'chunk' },
      { content: 'lo', type: 'chunk' },
      { type: 'done' },
    ])
  })

  it('reports an answer that stops before its end', async () => {
    const response = new Response('data: {"type":"chunk","content":"half"}\n\n')

    await expect(readChatStream(response, () => {})).rejects.toThrow('before the answer was complete')
  })
})

describe('generated text', () => {
  const render = (content: string) => renderToStaticMarkup(createElement(Markdown, { content }))

  it('renders the Markdown of an article', () => {
    const html = render(
      '## Purpose\n\nUses **tokens** and `code`.\n\n- one\n- two\n\n1. first\n\n```\nnpm test\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |',
    )

    expect(html).toContain('<h3')
    expect(html).toContain('<strong>tokens</strong>')
    expect(html).toContain('<li>one</li>')
    expect(html).toContain('<ol')
    expect(html).toContain('npm test')
    expect(html).toContain('<td')
  })

  it('never turns server text into markup or unsafe links', () => {
    const html = render('<img src=x onerror=alert(1)> [bad](javascript:alert(1)) [good](https://example.test)')

    expect(html).not.toContain('<img')
    expect(html).not.toContain('href="javascript:')
    expect(html).toContain('href="https://example.test"')
  })

  it('shortens an article to its first words', () => {
    expect(excerpt('# Title\n\n## Purpose\nKeeps **orders**.\n\n```\ncode\n```')).toBe('Keeps orders.')
    expect(excerpt('word '.repeat(100))).toHaveLength(181)
  })
})
