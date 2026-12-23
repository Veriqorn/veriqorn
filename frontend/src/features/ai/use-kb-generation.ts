import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useEffect, useRef } from 'react'

import { isRecord } from '@/lib/api'
import { useRuntime } from '@/providers/runtime-provider'

import { asNumber, asText, getData, percentOf, postData } from './api'

export function parseKbStatus(value: unknown) {
  const data = isRecord(value) ? value : {}
  const progress = isRecord(data.progress) ? data.progress : {}
  const current = asNumber(progress.current)
  const total = asNumber(progress.total)
  const topic = asText(progress.currentTopic)
  const status = asText(data.status)
  return {
    articleCount: asNumber(data.articleCount),
    isGenerating: data.isGenerating === true || status === 'running' || status === 'queued',
    lastGeneratedAt: asText(data.lastGeneratedAt),
    message: asText(data.message),
    percent: percentOf(current, total),
    progressLabel:
      total > 0 ? `Step ${current} of ${total}${topic ? `: ${topic}` : ''}` : topic || 'Preparing the generation…',
    status,
  }
}

/** The generation state of a project's knowledge base, followed while a job runs. */
export function useKbGeneration(projectId: string) {
  const { apiClient } = useRuntime()
  const queryClient = useQueryClient()
  const base = `/api/v1/projects/${encodeURIComponent(projectId)}/kb`
  const status = useQuery({
    queryFn: async () => parseKbStatus(await getData(apiClient, `${base}/status`)),
    queryKey: ['ai', 'kb', projectId, 'status'],
    refetchInterval: (query) => (query.state.data?.isGenerating ? 1500 : false),
  })
  const generate = useMutation({
    mutationFn: () => postData(apiClient, `${base}/generation-jobs`),
    onSuccess: () => queryClient.invalidateQueries({ queryKey: ['ai', 'kb', projectId, 'status'] }),
  })
  const running = generate.isPending || Boolean(status.data?.isGenerating)

  // When a job ends, the articles it wrote replace the ones on screen.
  const wasGenerating = useRef(false)
  const isGenerating = Boolean(status.data?.isGenerating)
  useEffect(() => {
    if (wasGenerating.current && !isGenerating) {
      void queryClient.invalidateQueries({
        predicate: (query) =>
          query.queryKey[0] === 'ai' && query.queryKey[1] === 'kb' && query.queryKey[2] === projectId && query.queryKey[3] !== 'status',
      })
    }
    wasGenerating.current = isGenerating
  }, [isGenerating, projectId, queryClient])

  return { generate, running, status }
}
