import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { LoaderCircle, RefreshCw } from 'lucide-react'
import { useEffect } from 'react'

import { ErrorState, LoadingState, NoticeAlert } from '@/components/ai/states'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Progress } from '@/components/ui/progress'
import {
  errorMessage,
  getData,
  type IndexJob,
  isJobActive,
  parseIndexCatalog,
  parseIndexJob,
  parseIndexJobs,
  percentOf,
  postData,
} from '@/features/ai/api'
import { DEFAULT_PROJECT_ID } from '@/lib/project-paths'
import { useRuntime } from '@/providers/runtime-provider'

export const INDEX_JOBS_QUERY_KEY = ['ai', 'index-jobs'] as const

const statusBadge = {
  completed: 'success',
  failed: 'destructive',
  queued: 'secondary',
  running: 'warning',
} as const

export function IndexingCard({ projectId }: { projectId: string }) {
  const { apiClient } = useRuntime()
  const queryClient = useQueryClient()
  const jobs = useQuery({
    queryFn: async () => parseIndexJobs(await getData(apiClient, '/api/v1/ai/index-jobs')),
    queryKey: INDEX_JOBS_QUERY_KEY,
    refetchInterval: (query) => (query.state.data?.some(isJobActive) ? 1500 : false),
  })
  const latest = jobs.data?.find((job) => job.projectId === projectId) ?? null
  const running = isJobActive(latest)

  // The server reports the catalog of the system project only.
  const isSystemProject = projectId === DEFAULT_PROJECT_ID
  const catalog = useQuery({
    enabled: isSystemProject,
    queryFn: async () => parseIndexCatalog(await getData(apiClient, '/api/v1/ai/index-catalog')),
    queryKey: ['ai', 'index-catalog'],
  })

  useEffect(() => {
    if (latest?.status !== 'completed') return
    void queryClient.invalidateQueries({ queryKey: ['ai', 'index-catalog'] })
  }, [latest?.id, latest?.status, queryClient])

  const start = useMutation({
    mutationFn: async () => parseIndexJob(await postData(apiClient, '/api/v1/ai/index-jobs', { projectId })),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: INDEX_JOBS_QUERY_KEY })
    },
  })

  return (
    <Card data-testid="ai-indexing">
      <CardHeader>
        <CardTitle className="text-base">Source index</CardTitle>
        <CardDescription>Reads the saved repositories of this project and makes them searchable.</CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {jobs.isLoading ? <LoadingState label="Loading indexing jobs…" /> : null}
        {jobs.isError ? (
          <ErrorState error={jobs.error} onRetry={() => void jobs.refetch()} title="Unable to load indexing jobs" />
        ) : null}
        {jobs.isSuccess && !latest ? (
          <p className="text-sm text-muted-foreground">This project has not been indexed yet.</p>
        ) : null}
        {latest ? <IndexJobStatus job={latest} /> : null}

        {isSystemProject && catalog.data?.generatedAt ? (
          <div className="space-y-2 rounded-xl border border-border p-4" data-testid="ai-index-catalog">
            <p className="text-sm font-medium">
              Current index: {catalog.data.repositoryIds.length}{' '}
              {catalog.data.repositoryIds.length === 1 ? 'repository' : 'repositories'}, {catalog.data.files.length}{' '}
              files, {catalog.data.chunkCount} chunks
            </p>
            <p className="text-xs text-muted-foreground">
              Built {new Date(catalog.data.generatedAt).toLocaleString()} from {catalog.data.repositoryIds.join(', ')}
            </p>
            <div className="flex flex-wrap gap-1.5">
              {catalog.data.files.slice(0, 12).map((file) => (
                <Badge className="max-w-full break-all font-mono font-normal" key={file} variant="outline">
                  {file}
                </Badge>
              ))}
              {catalog.data.files.length > 12 ? (
                <span className="text-xs text-muted-foreground">and {catalog.data.files.length - 12} more</span>
              ) : null}
            </div>
          </div>
        ) : null}

        {start.isError ? (
          <NoticeAlert notice={{ error: true, text: errorMessage(start.error, 'Failed to start indexing.') }} />
        ) : null}

        <Button disabled={running || start.isPending} onClick={() => start.mutate()} type="button">
          {running || start.isPending ? (
            <LoaderCircle className="h-4 w-4 animate-spin" />
          ) : (
            <RefreshCw className="h-4 w-4" />
          )}
          {running ? 'Indexing…' : 'Index now'}
        </Button>
      </CardContent>
    </Card>
  )
}

function IndexJobStatus({ job }: { job: IndexJob }) {
  const active = isJobActive(job)
  const { current, currentRepository, phase, total } = job.progress
  const percent = job.status === 'completed' ? 100 : percentOf(current, total)

  return (
    <div className="space-y-2" data-testid="ai-index-job">
      <div className="flex flex-wrap items-center gap-2 text-sm">
        <span className="font-medium">Last job</span>
        <Badge variant={statusBadge[job.status]}>{job.status}</Badge>
        <span className="text-xs text-muted-foreground">
          {job.startedAt ? `Started ${new Date(job.startedAt).toLocaleString()}` : ''}
          {job.finishedAt ? `, finished ${new Date(job.finishedAt).toLocaleString()}` : ''}
        </span>
      </div>
      {active ? (
        <>
          <Progress value={percent} />
          <p className="text-xs text-muted-foreground">
            {phase || 'Waiting to start'}
            {total > 0 ? ` (${current} of ${total})` : ''}
            {currentRepository ? ` · ${currentRepository}` : ''}
          </p>
        </>
      ) : null}
      {job.status === 'completed' ? (
        <p className="text-sm text-muted-foreground">{job.catalogChunks} chunks are in the index.</p>
      ) : null}
      {job.message ? (
        <Alert variant={job.status === 'failed' ? 'destructive' : 'default'}>
          <AlertDescription className="break-words">{job.message}</AlertDescription>
        </Alert>
      ) : null}
    </div>
  )
}
