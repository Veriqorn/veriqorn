import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, createElement } from 'react'
import { createRoot, type Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { normalizeResultsResponse } from '@/lib/queries'
import { LaunchResultsExplorer } from '@/routes/project-results-explorer'

const apiGet = vi.fn()

vi.mock('@/providers/runtime-provider', () => ({
  useRuntime: () => ({ apiClient: { get: apiGet } }),
}))

// Synthetic response in the shape of GET /projects/:projectId/runs/:runId/results.
const payload = (trace: Record<string, unknown> = {}) => ({
  items: [
    {
      attachments: [
        {
          id: 'trace-1',
          isTrace: true,
          name: 'trace',
          source: 'trace.zip',
          traceAssetUrl: 'http://localhost:3001/api/v1/public/traces/token',
          traceViewerUrl: 'http://localhost:3001/playwright-trace-viewer/index.html?trace=token',
          type: 'application/zip',
          ...trace,
        },
        { id: 'log-1', name: 'result.log', source: 'result.log', type: 'text/plain' },
      ],
      duration: 100,
      history: [],
      id: 'result-1',
      labels: [],
      name: 'checkout',
      retries: [],
      status: 'failed',
      steps: [
        {
          attachments: [{ id: 'shot-1', name: 'step.png', source: 'step.png', type: 'image/png' }],
          childSteps: [],
          id: 'step-1',
          name: 'pay',
          status: 'failed',
        },
      ],
      totalAttachments: 3,
    },
  ],
  meta: { brokenCount: 0, failedCount: 1, generatedAt: '2026-01-01T00:00:00.000Z', passedCount: 0, runId: '55', skippedCount: 0, totalAttachments: 3, totalResults: 1 },
  total: 1,
})

const flush = () => new Promise((resolve) => setTimeout(resolve, 0))

describe('result attachments and the trace viewer', () => {
  let container: HTMLDivElement
  let root: Root

  beforeEach(() => {
    container = document.createElement('div')
    document.body.appendChild(container)
    root = createRoot(container)
    vi.stubGlobal('fetch', vi.fn(async () => new Response('', { status: 404 })))
  })

  afterEach(() => {
    act(() => root.unmount())
    document.body.innerHTML = ''
    vi.unstubAllGlobals()
    apiGet.mockReset()
  })

  const click = async (label: string) => {
    const button = Array.from(document.querySelectorAll('button')).find((item) => item.textContent?.startsWith(label))
    expect(button, label).toBeTruthy()
    await act(async () => {
      button!.click()
      await flush()
    })
  }

  const openAttachments = async (response: ReturnType<typeof payload>) => {
    apiGet.mockResolvedValue(response)
    await act(async () => {
      root.render(
        createElement(
          QueryClientProvider,
          { client: new QueryClient() },
          createElement(LaunchResultsExplorer, {
            launchId: '55',
            onSelectResult: vi.fn(),
            onTabChange: vi.fn(),
            projectId: 'default',
            resultsResponse: normalizeResultsResponse(response),
            search: { resultId: 'result-1', tab: 'tests' },
          }),
        ),
      )
      await flush()
    })
    await click('Attachments')
  }

  it('lists files of the result together with files of its steps', async () => {
    await openAttachments(payload())

    expect(container.textContent).toContain('3 files from the result and its steps')
    expect(container.textContent).toContain('result.log')
    expect(container.textContent).toContain('step.png')
    expect(container.textContent).not.toContain('No attachments.')
  })

  it('keeps the origin of the viewer only when the server says it is safe', async () => {
    await openAttachments(payload({ viewerSameOrigin: true }))
    await click('Preview')

    expect(container.querySelectorAll('iframe')).toHaveLength(1)
    const frame = container.querySelector('iframe')
    expect(frame?.getAttribute('sandbox')).toBe('allow-downloads allow-same-origin allow-scripts')
    expect(frame?.getAttribute('src')).toBe('http://localhost:3001/playwright-trace-viewer/index.html?trace=token')
    expect(container.textContent).not.toContain('turned off on this server')
  })

  it.each([
    ['no flag', {}],
    ['a false flag', { viewerSameOrigin: false }],
    ['a flag that is not a boolean', { viewerSameOrigin: 'true' }],
  ])('offers a download instead of the viewer with %s', async (_case, trace) => {
    await openAttachments(payload(trace))
    await click('Preview')

    expect(container.querySelector('iframe')).toBeNull()
    expect(container.textContent).toContain('turned off on this server')
    const link = Array.from(container.querySelectorAll('a')).find((item) => item.textContent === 'Download trace')
    expect(link?.getAttribute('href')).toBe('http://localhost:3001/api/v1/projects/default/runs/55/attachments/trace-1')
    expect(link?.hasAttribute('download')).toBe(true)
  })

  it('opens the viewer full screen in the dialog with the same sandbox', async () => {
    await openAttachments(payload({ viewerSameOrigin: true }))
    await click('Full screen')

    const frames = document.querySelectorAll('[role="dialog"] iframe')
    expect(frames).toHaveLength(1)
    expect(frames[0]?.getAttribute('sandbox')).toBe('allow-downloads allow-same-origin allow-scripts')
    expect(document.querySelector('[role="dialog"]')?.className).toContain('h-[100dvh]')
  })

  it('does not open the viewer in the dialog without the flag', async () => {
    await openAttachments(payload())
    await click('Full screen')

    expect(document.querySelector('iframe')).toBeNull()
    expect(document.body.textContent).toContain('turned off on this server')
  })
})
