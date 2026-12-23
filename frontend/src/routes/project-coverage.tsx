import { useMutation, useQueries, useQueryClient } from '@tanstack/react-query'
import { createRoute, Link } from '@tanstack/react-router'
import { LoaderCircle, RefreshCw, Sparkles } from 'lucide-react'

import { EmptyState, ErrorState, LoadingState } from '@/components/ai/states'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from '@/components/ui/table'
import { asNumber, asRecords, asText, asTexts, errorMessage, getData, postData } from '@/features/ai/api'
import { useProjectAccess } from '@/features/ai/use-project-access'
import { isRecord } from '@/lib/api'
import { useRuntime } from '@/providers/runtime-provider'
import { projectLayoutRoute } from '@/routes/project-layout'

export const projectCoverageRoute = createRoute({
  component: CoverageRoute,
  getParentRoute: () => projectLayoutRoute,
  path: 'coverage',
})

function CoverageRoute() {
  const { projectId } = projectCoverageRoute.useParams()
  return <CoveragePage key={projectId} projectId={projectId} />
}

const priorityVariant = (priority: string) =>
  priority === 'critical' || priority === 'high' ? 'destructive' : priority === 'medium' ? 'warning' : 'secondary'

const percent = (share: number) => `${Math.round(share * 100)}%`

export function CoveragePage({ projectId }: { projectId: string }) {
  const { apiClient } = useRuntime()
  const queryClient = useQueryClient()
  const access = useProjectAccess(projectId)
  const base = `/api/v1/projects/${encodeURIComponent(projectId)}/test-coverage`
  const read = (part: string) => ({
    queryFn: () => getData(apiClient, `${base}/${part}`),
    queryKey: ['ai', 'coverage', projectId, part],
  })
  const queries = useQueries({
    queries: [read('summary'), read('modules'), read('gaps'), read('recommendations'), read('inventory')],
  })
  const [summaryQuery, modulesQuery, gapsQuery, recommendationsQuery, inventoryQuery] = queries

  const refresh = () => queryClient.invalidateQueries({ queryKey: ['ai', 'coverage', projectId] })
  const rebuild = useMutation({
    mutationFn: () => postData(apiClient, `${base}/inventory-jobs`),
    onSuccess: refresh,
  })
  const recommend = useMutation({
    mutationFn: () => postData(apiClient, `${base}/recommendation-jobs`),
    onSuccess: refresh,
  })

  const failed = queries.find((query) => query.isError)
  const loading = queries.some((query) => query.isLoading)
  const summary = isRecord(summaryQuery.data) ? summaryQuery.data : {}
  const inventory = isRecord(inventoryQuery.data) ? inventoryQuery.data : {}
  const hasInventory = asNumber(inventory.totalUnits) > 0
  const generatedAt = asText(inventory.generatedAt)
  const modules = asRecords(modulesQuery.data)
  const gaps = asRecords(gapsQuery.data)
  const recommendations = asRecords(recommendationsQuery.data)

  return (
    <div className="space-y-4" data-testid="coverage-page">
      <Card>
        <CardHeader className="gap-4 md:flex-row md:items-start md:justify-between md:space-y-0">
          <div className="space-y-1.5">
            <CardTitle>Test coverage</CardTitle>
            <CardDescription>
              How well the functional units of the project are covered by test results of the last 10 runs and by indexed
              test sources.
              {generatedAt ? ` Inventory built ${new Date(generatedAt).toLocaleString()}.` : ''}
            </CardDescription>
          </div>
          {access.canMaintain ? (
            <div className="flex shrink-0 flex-wrap gap-2">
              <Button disabled={rebuild.isPending} onClick={() => rebuild.mutate()} type="button" variant="outline">
                {rebuild.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : <RefreshCw className="h-4 w-4" />}
                {rebuild.isPending ? 'Rebuilding…' : 'Rebuild inventory'}
              </Button>
              <Button disabled={!hasInventory || recommend.isPending} onClick={() => recommend.mutate()} type="button">
                {recommend.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : <Sparkles className="h-4 w-4" />}
                {recommend.isPending ? 'Generating…' : 'Generate recommendations'}
              </Button>
            </div>
          ) : null}
        </CardHeader>
      </Card>

      {!access.canMaintain && !access.isLoading ? (
        <p className="text-sm text-muted-foreground">
          Project maintainers can rebuild the inventory and generate recommendations.
        </p>
      ) : null}
      {rebuild.isError ? (
        <Alert variant="destructive">
          <AlertDescription>{errorMessage(rebuild.error, 'Failed to rebuild the inventory.')}</AlertDescription>
        </Alert>
      ) : null}
      {recommend.isError ? (
        <Alert variant="destructive">
          <AlertDescription>{errorMessage(recommend.error, 'Failed to generate recommendations.')}</AlertDescription>
        </Alert>
      ) : null}

      {failed ? (
        <ErrorState error={failed.error} onRetry={() => void refresh()} title="Unable to load coverage" />
      ) : loading ? (
        <LoadingState label="Loading coverage…" />
      ) : !hasInventory ? (
        <EmptyState>
          <p>
            No inventory yet.{' '}
            {access.canMaintain
              ? 'Click Rebuild inventory to compute coverage from the last 10 runs.'
              : 'Ask a project maintainer to build it.'}
          </p>
          <p className="mt-2">
            Test sources count as evidence once a repository of this project is indexed
            {access.isAdmin ? (
              <>
                {' '}
                in{' '}
                <Link className="text-primary underline" search={{ section: 'ai-analysis' }} to="/settings">
                  Settings → AI Analysis
                </Link>
              </>
            ) : null}
            .
          </p>
        </EmptyState>
      ) : (
        <>
          <section className="grid gap-4 sm:grid-cols-2 xl:grid-cols-4">
            <Metric label="Coverage score (0–100)" value={asNumber(summary.projectCoverageScore).toFixed(1)} />
            <Metric label="Units" value={String(asNumber(summary.totalUnits))} />
            <Metric label="Covered units" value={String(asNumber(summary.coveredUnits))} />
            <Metric
              detail={asText(summary.confidenceBand) ? `${asText(summary.confidenceBand)} confidence` : ''}
              label="Confidence"
              value={percent(asNumber(summary.projectConfidence))}
            />
          </section>

          <Section description="Coverage score per module." title="Module breakdown">
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Module</TableHead>
                  <TableHead className="text-right">Score</TableHead>
                  <TableHead className="text-right">Units covered</TableHead>
                  <TableHead className="text-right">Confidence</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {modules.map((module) => (
                  <TableRow key={asText(module.moduleKey)}>
                    <TableCell className="font-medium">{asText(module.moduleKey)}</TableCell>
                    <TableCell className="text-right">{asNumber(module.coverageScore).toFixed(1)}</TableCell>
                    <TableCell className="text-right">
                      {asNumber(module.coveredUnits)}/{asNumber(module.unitCount)}
                    </TableCell>
                    <TableCell className="text-right">{percent(asNumber(module.averageConfidence))}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </Section>

          <Section description="Units with little effective coverage, most important first." title="Top coverage gaps">
            {gaps.length === 0 ? (
              <p className="text-sm text-muted-foreground">No gaps were detected.</p>
            ) : (
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>Unit</TableHead>
                    <TableHead>Module</TableHead>
                    <TableHead>Priority</TableHead>
                    <TableHead className="text-right">Coverage</TableHead>
                    <TableHead>Reason</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {gaps.map((gap) => (
                    <TableRow key={asText(gap.unitId)}>
                      <TableCell className="font-medium">{asText(gap.displayName)}</TableCell>
                      <TableCell>{asText(gap.moduleKey)}</TableCell>
                      <TableCell>
                        <Badge variant={priorityVariant(asText(gap.priority))}>{asText(gap.priority)}</Badge>
                      </TableCell>
                      <TableCell className="text-right">{(asNumber(gap.effectiveCoverage) * 100).toFixed(1)}%</TableCell>
                      <TableCell className="text-xs text-muted-foreground">{asText(gap.reason)}</TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            )}
          </Section>

          <Section description="Suggestions to close the gaps with the highest risk." title="Recommendations">
            {recommendations.length === 0 ? (
              <p className="text-sm text-muted-foreground">
                No recommendations yet.{access.canMaintain ? ' Click Generate recommendations.' : ''}
              </p>
            ) : (
              <ul className="space-y-3">
                {recommendations.map((recommendation) => (
                  <li
                    className="rounded-xl border border-border p-4"
                    data-testid="coverage-recommendation"
                    key={asText(recommendation.id)}
                  >
                    <div className="flex flex-wrap items-start justify-between gap-2">
                      <div className="min-w-0">
                        <p className="font-medium">{asText(recommendation.title) || asText(recommendation.displayName)}</p>
                        <p className="text-xs text-muted-foreground">
                          {asText(recommendation.moduleKey)} · {asText(recommendation.displayName)}
                        </p>
                      </div>
                      <Badge variant={priorityVariant(asText(recommendation.priority))}>
                        {asText(recommendation.priority)}
                      </Badge>
                    </div>
                    <p className="mt-2 text-sm text-muted-foreground">{asText(recommendation.rationale)}</p>
                    <ul className="mt-2 list-disc pl-5 text-sm">
                      {asTexts(recommendation.suggestedActions).map((action) => (
                        <li key={action}>{action}</li>
                      ))}
                    </ul>
                  </li>
                ))}
              </ul>
            )}
          </Section>
        </>
      )}
    </div>
  )
}

function Metric({ detail, label, value }: { detail?: string; label: string; value: string }) {
  return (
    <Card>
      <CardContent className="pt-6">
        <p className="text-3xl font-semibold tracking-tight">{value}</p>
        <p className="mt-1 text-xs uppercase tracking-wide text-muted-foreground">{label}</p>
        {detail ? <p className="mt-1 text-xs text-muted-foreground">{detail}</p> : null}
      </CardContent>
    </Card>
  )
}

function Section({ children, description, title }: { children: React.ReactNode; description: string; title: string }) {
  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-base">{title}</CardTitle>
        <CardDescription>{description}</CardDescription>
      </CardHeader>
      <CardContent className="overflow-x-auto">{children}</CardContent>
    </Card>
  )
}
