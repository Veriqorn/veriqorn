import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { LoaderCircle, RefreshCw, Send } from 'lucide-react'
import { useState } from 'react'

import { Markdown } from '@/components/ai/markdown'
import { EmptyState, ErrorState, LoadingState } from '@/components/ai/states'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Textarea } from '@/components/ui/textarea'
import {
  type AnalysisMessage,
  errorMessage,
  type FailureAnalysis,
  getData,
  parseAnalysisMessages,
  parseFailureAnalysis,
  postData,
} from '@/features/ai/api'
import { isApiError, isRecord } from '@/lib/api'
import { useAuth } from '@/providers/auth-provider'
import { useRuntime } from '@/providers/runtime-provider'
import type { TestResult } from '@/types'

/** The name the server reports when no language model wrote the analysis. */
const WITHOUT_MODEL = 'deterministic-evidence-v1'

export function ResultAiAnalysis({ launchId, result }: { launchId: string; result: TestResult }) {
  if (result.status !== 'failed' && result.status !== 'broken') {
    return <EmptyState>AI analysis is available only for failed or broken results.</EmptyState>
  }
  return <FailureAnalysisPanel launchId={launchId} result={result} />
}

function FailureAnalysisPanel({ launchId, result }: { launchId: string; result: TestResult }) {
  const { apiClient } = useRuntime()
  const queryClient = useQueryClient()
  // The server knows a result by its own id; `uuid` is the one of the imported report.
  const resultId = result.id
  const runId = Number(launchId) || 0
  const queryKey = ['ai', 'failure-analysis', resultId]

  const analyze = async () => {
    const analysis = parseFailureAnalysis(
      await postData(apiClient, '/api/v1/ai/failure-analyses', {
        failureMessage: result.diagnostics?.message || undefined,
        includeHistory: true,
        includeLogs: true,
        includeTrace: true,
        resultId,
        runId,
        stackTrace: result.diagnostics?.stackTrace || undefined,
        testName: result.name,
        topK: 8,
      }),
    )
    if (!analysis) throw new Error('The server returned an unreadable analysis.')
    return analysis
  }

  // The stored analysis is shown when there is one, otherwise it is made now.
  const analysis = useQuery({
    queryFn: async () => {
      try {
        const stored = parseFailureAnalysis(
          await getData(apiClient, `/api/v1/ai/failure-analyses/by-result/${encodeURIComponent(resultId)}`),
        )
        if (stored) return stored
      } catch (error) {
        if (!isApiError(error) || error.status !== 404) throw error
      }
      return analyze()
    },
    queryKey,
    retry: false,
    staleTime: Number.POSITIVE_INFINITY,
  })

  const again = useMutation({
    mutationFn: analyze,
    onSuccess: (next) => queryClient.setQueryData(queryKey, next),
  })

  return (
    <div className="space-y-4" data-testid="ai-analysis">
      {analysis.isLoading ? <LoadingState label="Analysing the failure. A local model can take a minute." /> : null}
      {analysis.isError ? (
        <ErrorState error={analysis.error} onRetry={() => void analysis.refetch()} title="AI analysis failed" />
      ) : null}

      {analysis.data ? (
        <>
          <Analysis analysis={analysis.data} />
          {again.isError ? (
            <Alert variant="destructive">
              <AlertDescription className="break-words">
                {errorMessage(again.error, 'Failed to analyse the failure again.')}
              </AlertDescription>
            </Alert>
          ) : null}
          <Button disabled={again.isPending} onClick={() => again.mutate()} size="sm" type="button" variant="outline">
            <RefreshCw className={`h-3.5 w-3.5 ${again.isPending ? 'animate-spin' : ''}`} />
            {again.isPending ? 'Analysing…' : 'Re-analyze'}
          </Button>
        </>
      ) : null}

      <FollowUpChat resultId={resultId} runId={runId} />
    </div>
  )
}

const Heading = ({ children }: { children: React.ReactNode }) => (
  <h4 className="text-[11px] font-semibold uppercase tracking-[0.18em] text-muted-foreground">{children}</h4>
)

function Analysis({ analysis }: { analysis: FailureAnalysis }) {
  const { user } = useAuth()
  const confidence = Math.round(analysis.confidence * 100)

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
        <Badge variant="outline">{analysis.model}</Badge>
        <Badge variant={confidence >= 80 ? 'success' : confidence >= 50 ? 'warning' : 'secondary'}>
          Confidence {confidence}%
        </Badge>
        {analysis.generatedAt ? <span>{new Date(analysis.generatedAt).toLocaleString()}</span> : null}
      </div>

      {analysis.model === WITHOUT_MODEL ? (
        <Alert variant="warning">
          <AlertDescription>
            No language model answered, so this only summarises the evidence.{' '}
            {user?.role === 'admin' ? (
              <a className="underline" href="/settings?section=ai-analysis">
                Check the AI connection
              </a>
            ) : (
              'Ask an administrator to check the AI connection.'
            )}
          </AlertDescription>
        </Alert>
      ) : null}

      <section className="space-y-2">
        <Heading>Summary</Heading>
        <Markdown content={analysis.summary} />
      </section>

      <section className="space-y-2">
        <Heading>Likely root causes</Heading>
        {analysis.likelyRootCauses.length === 0 ? (
          <p className="text-sm text-muted-foreground">No root causes were returned.</p>
        ) : (
          <ul className="list-disc space-y-1.5 pl-5 text-sm">
            {analysis.likelyRootCauses.map((cause) => (
              <li className="break-words" key={cause}>
                {cause}
              </li>
            ))}
          </ul>
        )}
      </section>

      <section className="space-y-2">
        <Heading>Evidence ({analysis.evidence.length})</Heading>
        {analysis.evidence.length === 0 ? (
          <p className="text-sm text-muted-foreground">No supporting evidence was found.</p>
        ) : (
          analysis.evidence.map((item, index) => (
            <div className="space-y-2 rounded-xl border border-border p-3" key={`${item.uri}:${index}`}>
              <div className="flex flex-wrap items-start justify-between gap-2">
                <div className="min-w-0 flex-1">
                  <p className="break-words text-sm font-medium">{item.title}</p>
                  {item.uri ? <p className="break-all text-xs text-muted-foreground">{item.uri}</p> : null}
                </div>
                <div className="flex shrink-0 items-center gap-2 text-xs">
                  {item.source ? <Badge variant="secondary">{item.source}</Badge> : null}
                  <span className="font-semibold">{Math.round(item.relevanceScore * 100)}%</span>
                </div>
              </div>
              {item.snippet ? (
                <pre className="max-h-40 overflow-auto rounded-lg bg-secondary p-2 font-mono text-[11px] leading-4">
                  {item.snippet}
                </pre>
              ) : null}
            </div>
          ))
        )}
      </section>

      {analysis.warnings.length > 0 ? (
        <Alert variant="warning">
          <AlertDescription className="space-y-1 break-words text-xs">
            {analysis.warnings.map((warning) => (
              <p key={warning}>{warning}</p>
            ))}
          </AlertDescription>
        </Alert>
      ) : null}
    </div>
  )
}

function FollowUpChat({ resultId, runId }: { resultId: string; runId: number }) {
  const { apiClient } = useRuntime()
  const queryClient = useQueryClient()
  const [draft, setDraft] = useState('')
  const queryKey = ['ai', 'failure-chat', resultId]
  const path = `/api/v1/ai-analysis/chat/${encodeURIComponent(resultId)}`

  const messages = useQuery({
    queryFn: async () => parseAnalysisMessages(await getData(apiClient, path)),
    queryKey,
  })
  const send = useMutation({
    mutationFn: async (content: string) => {
      const data = await postData(apiClient, path, { content, testRunId: runId })
      const answer = isRecord(data) ? data : {}
      return parseAnalysisMessages([answer.userMessage, answer.assistantMessage])
    },
    onError: () => queryClient.invalidateQueries({ queryKey }),
    onSuccess: (added) => {
      queryClient.setQueryData<AnalysisMessage[]>(queryKey, (current = []) => [...current, ...added])
      setDraft('')
    },
  })

  const submit = () => {
    const content = draft.trim()
    if (content && !send.isPending) send.mutate(content)
  }

  return (
    <section className="space-y-3 border-t border-border pt-4" data-testid="ai-follow-up">
      <div>
        <h4 className="text-sm font-semibold">Ask about this failure</h4>
        <p className="text-xs text-muted-foreground">Everyone in the project sees this discussion.</p>
      </div>
      {messages.isLoading ? <LoadingState label="Loading the discussion…" /> : null}
      {messages.isError ? (
        <ErrorState error={messages.error} onRetry={() => void messages.refetch()} title="Unable to load the discussion" />
      ) : null}
      {messages.data?.length === 0 ? <p className="text-sm text-muted-foreground">No questions yet.</p> : null}
      {messages.data?.map((message) => (
        <div
          className={`rounded-xl border border-border p-3 ${message.role === 'user' ? 'bg-secondary' : 'bg-card'}`}
          data-testid={`ai-message-${message.role}`}
          key={message.id}
        >
          <p className="mb-1 text-xs font-semibold text-muted-foreground">
            {message.role === 'assistant' ? 'Veriqorn AI' : message.authorName || 'You'}
            {message.createdAt ? ` · ${new Date(message.createdAt).toLocaleString()}` : ''}
          </p>
          {message.role === 'assistant' ? (
            <Markdown content={message.content} />
          ) : (
            <p className="whitespace-pre-wrap break-words text-sm">{message.content}</p>
          )}
        </div>
      ))}
      {send.isPending ? <LoadingState label="Waiting for the answer…" /> : null}
      {send.isError ? (
        <Alert variant="destructive">
          <AlertDescription className="break-words">{errorMessage(send.error, 'Failed to send.')}</AlertDescription>
        </Alert>
      ) : null}
      <form
        className="flex items-end gap-2"
        onSubmit={(event) => {
          event.preventDefault()
          submit()
        }}
      >
        <Textarea
          aria-label="Follow-up question"
          className="min-h-[60px] flex-1 resize-none"
          disabled={send.isPending}
          maxLength={8000}
          onChange={(event) => setDraft(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing) {
              event.preventDefault()
              submit()
            }
          }}
          placeholder="Ask a follow-up question…"
          value={draft}
        />
        <Button disabled={send.isPending || !draft.trim()} size="sm" type="submit">
          {send.isPending ? <LoaderCircle className="h-3.5 w-3.5 animate-spin" /> : <Send className="h-3.5 w-3.5" />}
          Send
        </Button>
      </form>
    </section>
  )
}
