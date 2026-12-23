import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, createElement, type ReactNode } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { ResultAiAnalysis } from '@/components/ai/result-ai-analysis'
import { AiAnalysisSection } from '@/components/settings/ai-analysis-section'
import { ApiError } from '@/lib/api'
import { CodeChatPage } from '@/routes/code-chat'
import { CoveragePage } from '@/routes/project-coverage'
import type { TestResult } from '@/types'

const api = { delete: vi.fn(), get: vi.fn(), post: vi.fn(), put: vi.fn(), requestRaw: vi.fn() }
const session = { user: { id: '7', name: 'Synthetic', role: 'user' } }

vi.mock('@/providers/runtime-provider', () => ({ useRuntime: () => ({ apiClient: api }) }))
vi.mock('@/providers/auth-provider', () => ({ useAuth: () => session }))
vi.mock('@tanstack/react-router', async (original) => ({
  ...(await original<typeof import('@tanstack/react-router')>()),
  Link: ({ children }: { children: ReactNode }) => createElement('a', null, children),
}))

const data = (value: unknown) => ({ data: value })
const missing = () => new ApiError({ body: null, message: 'No analysis found', status: 404, url: '' })
const flush = async () => {
  for (let turn = 0; turn < 5; turn += 1) await act(() => new Promise((resolve) => setTimeout(resolve, 0)))
}

let container: HTMLDivElement
let root: Root

beforeEach(() => {
  container = document.createElement('div')
  document.body.appendChild(container)
  root = createRoot(container)
  session.user.role = 'user'
})

afterEach(() => {
  act(() => root.unmount())
  document.body.innerHTML = ''
  for (const mock of Object.values(api)) mock.mockReset()
})

const render = async (node: ReactNode) => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  await act(async () => root.render(createElement(QueryClientProvider, { client }, node)))
  await flush()
}

const button = (label: string) =>
  Array.from(container.querySelectorAll('button')).find(
    (item) => item.textContent === label || item.getAttribute('aria-label') === label,
  )

const click = async (label: string) => {
  expect(button(label), label).toBeTruthy()
  await act(async () => button(label)!.click())
  await flush()
}

const type = async (element: HTMLTextAreaElement, value: string) => {
  const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value')!.set!
  await act(async () => {
    setter.call(element, value)
    element.dispatchEvent(new Event('input', { bubbles: true }))
  })
}

const failed = {
  diagnostics: { message: 'Expected 200, got 500' },
  id: '11111111-1111-4111-8111-111111111111',
  name: 'checkout',
  status: 'failed',
  // The id in the imported report, which the server does not know.
  uuid: '22222222-2222-4222-8222-222222222222',
} as TestResult

const analysis = {
  confidence: 0.6,
  evidence: [{ relevanceScore: 0.9, source: 'repository', title: 'checkout.ts', uri: 'app/checkout.ts' }],
  likelyRootCauses: ['The service is down'],
  model: 'synthetic-model',
  summary: 'The request failed.',
  warnings: [],
}

describe('failure analysis of a result', () => {
  it('asks for nothing about a passed result', async () => {
    await render(createElement(ResultAiAnalysis, { launchId: '5', result: { ...failed, status: 'passed' } }))

    expect(container.textContent).toContain('only for failed or broken results')
    expect(api.get).not.toHaveBeenCalled()
  })

  it('analyses a failure that has no stored analysis, then answers a follow-up', async () => {
    api.get.mockImplementation(async (path: string) => {
      if (path.includes('by-result')) throw missing()
      return data([])
    })
    api.post.mockImplementation(async (path: string) =>
      path === '/api/v1/ai/failure-analyses'
        ? data(analysis)
        : data({
            assistantMessage: { content: 'Restart it.', id: 2, role: 'assistant' },
            userMessage: { content: 'What now?', id: 1, role: 'user' },
          }),
    )
    await render(createElement(ResultAiAnalysis, { launchId: '5', result: failed }))

    expect(api.post).toHaveBeenCalledWith(
      '/api/v1/ai/failure-analyses',
      expect.objectContaining({ failureMessage: 'Expected 200, got 500', resultId: failed.id, runId: 5 }),
    )
    expect(container.textContent).toContain('The service is down')
    expect(container.textContent).toContain('Confidence 60%')
    expect(container.textContent).toContain('checkout.ts')

    await type(container.querySelector('textarea')!, 'What now?')
    await click('Send')

    expect(api.post).toHaveBeenCalledWith(`/api/v1/ai-analysis/chat/${failed.id}`, { content: 'What now?', testRunId: 5 })
    expect(container.querySelector('[data-testid="ai-message-assistant"]')?.textContent).toContain('Restart it.')
  })

  it('shows the stored analysis without making a new one, and the message of a failure', async () => {
    api.get.mockImplementation(async (path: string) => data(path.includes('by-result') ? analysis : []))
    api.post.mockRejectedValue(new Error('The model did not answer'))
    await render(createElement(ResultAiAnalysis, { launchId: '5', result: failed }))

    expect(api.post).not.toHaveBeenCalled()
    await click('Re-analyze')
    expect(container.textContent).toContain('The model did not answer')
    expect(container.textContent).toContain('The request failed.')
  })
})

describe('project permissions', () => {
  const coverage = (projectRole: string) =>
    api.get.mockImplementation(async (path: string) => {
      if (path.endsWith('/members')) return data([{ projectRole, userId: 7 }])
      if (path.endsWith('/summary')) return data({ projectCoverageScore: 41.25, totalUnits: 4 })
      if (path.endsWith('/inventory')) return data({ totalUnits: 4 })
      return data([])
    })

  it('lets a viewer read coverage but not rebuild it', async () => {
    coverage('viewer')
    await render(createElement(CoveragePage, { projectId: 'default' }))

    expect(container.textContent).toContain('41.3')
    expect(button('Rebuild inventory')).toBeUndefined()
    expect(container.textContent).toContain('Project maintainers can rebuild')
  })

  it('lets a maintainer rebuild and shows the server message when it fails', async () => {
    coverage('maintainer')
    api.post.mockRejectedValue(new Error('The coverage inventory of this project is too large'))
    await render(createElement(CoveragePage, { projectId: 'default' }))
    await click('Rebuild inventory')

    expect(api.post).toHaveBeenCalledWith('/api/v1/projects/default/test-coverage/inventory-jobs', {})
    expect(container.textContent).toContain('too large')
  })

  it('reads no AI settings for a user who is not an administrator', async () => {
    await render(createElement(AiAnalysisSection, { isAdmin: false }))

    expect(container.textContent).toContain('Administrator access required')
    expect(api.get).not.toHaveBeenCalled()
  })
})

describe('code chat', () => {
  const stream = (...events: unknown[]) =>
    new Response(events.map((event) => `data: ${JSON.stringify(event)}\n\n`).join(''))

  beforeEach(() => {
    api.get.mockImplementation(async (path: string) =>
      data(path.endsWith('/conversations') ? [{ id: 3, title: 'New Chat' }] : []),
    )
  })

  const ask = async (question: string) => {
    await render(createElement(CodeChatPage))
    const open = Array.from(container.querySelectorAll('button')).find((item) => item.textContent === 'New Chat')!
    await act(async () => open.click())
    await flush()
    await type(container.querySelector('textarea')!, question)
    await click('Send')
  }

  it('sends a question and shows the error of the server', async () => {
    api.requestRaw.mockResolvedValue(stream({ message: 'LLM is not configured', type: 'error' }))
    await ask('Why?')

    expect(api.requestRaw).toHaveBeenCalledWith(
      '/api/v1/chat/conversations/3/message-streams',
      expect.objectContaining({ body: JSON.stringify({ content: 'Why?' }), method: 'POST' }),
    )
    expect(container.textContent).toContain('LLM is not configured')
    // Not an administrator, so the connection is never asked for.
    expect(api.get).not.toHaveBeenCalledWith('/api/v1/settings/aiLlmConnection')
  })

  it('reads the saved messages after the answer and deletes a conversation', async () => {
    api.requestRaw.mockResolvedValue(stream({ content: 'Because.', type: 'chunk' }, { type: 'done' }))
    api.delete.mockResolvedValue(null)
    await ask('Why?')

    const reads = api.get.mock.calls.filter(([path]) => String(path).endsWith('/3/messages'))
    expect(reads.length).toBeGreaterThan(1)
    await click('Delete New Chat')
    expect(api.delete).toHaveBeenCalledWith('/api/v1/chat/conversations/3')
  })
})
