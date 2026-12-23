import { useQuery } from '@tanstack/react-query'
import { createRoute, Link, useNavigate } from '@tanstack/react-router'
import { LoaderCircle, RefreshCw, Sparkles, X } from 'lucide-react'
import { useState } from 'react'

import { KnowledgeChat } from '@/components/ai/knowledge-chat'
import { Markdown } from '@/components/ai/markdown'
import { EmptyState, ErrorState, LoadingState } from '@/components/ai/states'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Progress } from '@/components/ui/progress'
import { asNumber, asRecords, asText, errorMessage, getData } from '@/features/ai/api'
import { useKbGeneration } from '@/features/ai/use-kb-generation'
import { useProjectAccess } from '@/features/ai/use-project-access'
import { isRecord } from '@/lib/api'
import { cn } from '@/lib/utils'
import { useRuntime } from '@/providers/runtime-provider'
import { projectLayoutRoute } from '@/routes/project-layout'

export const projectKnowledgeBaseRoute = createRoute({
  component: KnowledgeBaseRoute,
  getParentRoute: () => projectLayoutRoute,
  path: 'knowledge-base',
  validateSearch: (search: Record<string, unknown>): { article?: string } =>
    typeof search.article === 'string' && search.article ? { article: search.article } : {},
})

function KnowledgeBaseRoute() {
  const { projectId } = projectKnowledgeBaseRoute.useParams()
  const { article } = projectKnowledgeBaseRoute.useSearch()
  const navigate = useNavigate()

  return (
    <KnowledgeBasePage
      key={projectId}
      onSelect={(slug) =>
        void navigate({
          params: { projectId: encodeURIComponent(projectId) },
          search: slug ? { article: slug } : {},
          to: '/projects/$projectId/knowledge-base',
        })
      }
      projectId={projectId}
      selected={article}
    />
  )
}

export function KnowledgeBasePage({
  onSelect,
  projectId,
  selected,
}: {
  onSelect: (slug: string | undefined) => void
  projectId: string
  selected: string | undefined
}) {
  const { apiClient } = useRuntime()
  const access = useProjectAccess(projectId)
  const { generate, running, status } = useKbGeneration(projectId)
  const [category, setCategory] = useState('')
  const base = `/api/v1/projects/${encodeURIComponent(projectId)}/kb`

  const articles = useQuery({
    queryFn: async () =>
      asRecords(
        await getData(apiClient, `${base}/articles${category ? `?category=${encodeURIComponent(category)}` : ''}`),
      ).map((entry) => ({
        category: asText(entry.category),
        excerpt: excerpt(asText(entry.content)),
        slug: asText(entry.slug),
        title: asText(entry.title),
      })),
    queryKey: ['ai', 'kb', projectId, 'articles', category],
  })
  const categories = useQuery({
    queryFn: async () =>
      asRecords(await getData(apiClient, `${base}/categories`)).map((entry) => ({
        category: asText(entry.category),
        count: asNumber(entry.count),
      })),
    queryKey: ['ai', 'kb', projectId, 'categories'],
  })

  const current = status.data
  const list = articles.data ?? []
  const lastGenerated = current?.lastGeneratedAt
    ? `Last generated ${new Date(current.lastGeneratedAt).toLocaleString()}.`
    : 'Never generated.'
  const refreshing = articles.isFetching || categories.isFetching || status.isFetching

  return (
    <div className="space-y-4" data-testid="knowledge-base-page">
      <Card>
        <CardHeader className="gap-4 md:flex-row md:items-start md:justify-between md:space-y-0">
          <div className="space-y-1.5">
            <CardTitle>Project documentation</CardTitle>
            <CardDescription>
              Documentation written from the indexed source code of the project.
              {current ? ` ${current.articleCount} articles. ${lastGenerated}` : ''}
            </CardDescription>
          </div>
          <div className="flex shrink-0 flex-wrap gap-2">
            <Button
              disabled={refreshing}
              onClick={() => {
                void status.refetch()
                void articles.refetch()
                void categories.refetch()
              }}
              type="button"
              variant="outline"
            >
              <RefreshCw className={cn('h-4 w-4', refreshing && 'animate-spin')} />
              Refresh
            </Button>
            {access.canMaintain ? (
              <Button disabled={running} onClick={() => generate.mutate()} type="button">
                {running ? <LoaderCircle className="h-4 w-4 animate-spin" /> : <Sparkles className="h-4 w-4" />}
                {running ? 'Generating…' : 'Generate knowledge base'}
              </Button>
            ) : null}
          </div>
        </CardHeader>
        {running && current ? (
          <CardContent className="space-y-2" data-testid="kb-progress">
            <Progress value={current.percent} />
            <p className="text-xs text-muted-foreground">
              {current.progressLabel} Existing articles stay until the new ones are ready.
            </p>
          </CardContent>
        ) : null}
      </Card>

      {generate.isError ? (
        <Alert variant="destructive">
          <AlertDescription>{errorMessage(generate.error, 'Failed to start generation.')}</AlertDescription>
        </Alert>
      ) : null}
      {current?.status === 'failed' && !running ? (
        <Alert data-testid="kb-failed" variant="destructive">
          <AlertDescription className="break-words">
            {current.message || 'The last generation failed.'}
            {access.isAdmin ? (
              <>
                {' '}
                <Link className="underline" search={{ section: 'ai-analysis' }} to="/settings">
                  Open AI Analysis settings
                </Link>
              </>
            ) : null}
          </AlertDescription>
        </Alert>
      ) : null}
      {status.isError ? (
        <ErrorState error={status.error} onRetry={() => void status.refetch()} title="Unable to load the generation status" />
      ) : null}

      {articles.isError ? (
        <ErrorState error={articles.error} onRetry={() => void articles.refetch()} title="Unable to load articles" />
      ) : null}
      {articles.isLoading ? <LoadingState label="Loading articles…" /> : null}

      {(current?.articleCount ?? list.length) > 0 ? <KnowledgeChat article={selected} projectId={projectId} /> : null}

      {categories.data && categories.data.length > 0 ? (
        <div aria-label="Categories" className="flex flex-wrap gap-2" role="group">
          {[{ category: '', count: current?.articleCount ?? 0 }, ...categories.data].map((entry) => (
            <Button
              aria-pressed={category === entry.category}
              key={entry.category || 'all'}
              onClick={() => setCategory(entry.category)}
              size="sm"
              type="button"
              variant={category === entry.category ? 'default' : 'outline'}
            >
              {entry.category || 'All'} ({entry.count})
            </Button>
          ))}
        </div>
      ) : null}

      {articles.isSuccess && list.length === 0 ? (
        <EmptyState>
          {access.canMaintain
            ? 'No articles yet. Index a repository of this project, then click Generate knowledge base.'
            : 'No articles yet. A project maintainer can generate them.'}
        </EmptyState>
      ) : null}

      {list.length > 0 ? (
        <div className={cn('grid items-start gap-4', selected && 'xl:grid-cols-[0.36fr_0.64fr]')}>
          <ul className={cn('space-y-2', selected && 'hidden xl:block')} data-testid="kb-article-list">
            {list.map((article) => (
              <li key={article.slug}>
                <button
                  aria-current={selected === article.slug}
                  className={cn(
                    'block w-full rounded-xl border bg-card px-4 py-3 text-left transition hover:border-primary/60',
                    selected === article.slug ? 'border-primary' : 'border-border',
                  )}
                  onClick={() => onSelect(article.slug)}
                  type="button"
                >
                  <span className="block text-sm font-semibold">{article.title}</span>
                  <span className="mt-0.5 block text-xs text-muted-foreground">{article.category}</span>
                  <span className="mt-1 line-clamp-2 block text-xs text-muted-foreground">{article.excerpt}</span>
                </button>
              </li>
            ))}
          </ul>
          {selected ? <Article base={base} onClose={() => onSelect(undefined)} projectId={projectId} slug={selected} /> : null}
        </div>
      ) : null}
    </div>
  )
}

/** The first words of an article, without the Markdown marks. */
export function excerpt(content: string) {
  const text = content
    .replace(/```[\s\S]*?```/g, ' ')
    .split('\n')
    .filter((line) => !line.startsWith('#'))
    .join(' ')
    .replace(/[*`>|]|^\s*-\s+/g, '')
    .replace(/\s+-\s+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim()
  return text.length > 180 ? `${text.slice(0, 180)}…` : text
}

function Article({
  base,
  onClose,
  projectId,
  slug,
}: {
  base: string
  onClose: () => void
  projectId: string
  slug: string
}) {
  const { apiClient } = useRuntime()
  const article = useQuery({
    queryFn: async () => {
      const data = await getData(apiClient, `${base}/articles/${encodeURIComponent(slug)}`)
      const record = isRecord(data) ? data : {}
      return {
        category: asText(record.category),
        content: asText(record.content),
        generatedAt: asText(record.generatedAt),
        title: asText(record.title),
      }
    },
    queryKey: ['ai', 'kb', projectId, 'article', slug],
    retry: false,
  })
  const content = article.data?.content.replace(/^\s*#\s+[^\n]*\n+/, '') ?? ''

  return (
    <Card data-testid="kb-article">
      <CardHeader className="flex-row items-start justify-between gap-3 space-y-0">
        <div className="min-w-0 space-y-2">
          <CardTitle className="break-words">{article.data?.title ?? 'Article'}</CardTitle>
          {article.data ? (
            <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
              <Badge variant="outline">{article.data.category}</Badge>
              {article.data.generatedAt ? <span>Generated {new Date(article.data.generatedAt).toLocaleString()}</span> : null}
            </div>
          ) : null}
        </div>
        <Button aria-label="Close article" onClick={onClose} size="sm" type="button" variant="ghost">
          <X className="h-4 w-4" />
          Close
        </Button>
      </CardHeader>
      <CardContent>
        {article.isLoading ? <LoadingState label="Loading the article…" /> : null}
        {article.isError ? <ErrorState error={article.error} title="Unable to load the article" /> : null}
        {article.data ? <Markdown content={content} /> : null}
      </CardContent>
    </Card>
  )
}
