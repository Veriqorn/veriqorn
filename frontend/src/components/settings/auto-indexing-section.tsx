import { useMutation, useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { LoaderCircle } from 'lucide-react'
import { useState } from 'react'

import { ErrorState, LoadingState, type Notice, NoticeAlert } from '@/components/ai/states'
import { AdminRequired } from '@/components/settings/ai-analysis-section'
import { CheckboxField, Field, SelectField } from '@/components/settings/ai-form-controls'
import { IndexingCard } from '@/components/settings/ai-indexing-card'
import { ProjectPicker, useProjectChoice } from '@/components/settings/ai-project-picker'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Textarea } from '@/components/ui/textarea'
import { asNumber, asText, asTexts, errorMessage, getData, readSetting, writeSetting } from '@/features/ai/api'
import { useKbGeneration } from '@/features/ai/use-kb-generation'
import { isRecord } from '@/lib/api'
import { encodeProjectId } from '@/lib/project-paths'
import { useRuntime } from '@/providers/runtime-provider'

export function AutoIndexingSection({ isAdmin }: { isAdmin: boolean }) {
  if (!isAdmin) return <AdminRequired what="indexing and knowledge base generation" />
  return <AutoIndexingSettings />
}

function AutoIndexingSettings() {
  const choice = useProjectChoice()
  return (
    <div className="space-y-6" data-testid="auto-indexing-settings">
      <AutoIndexCard />
      <ProjectPicker {...choice} />
      <p className="text-sm text-muted-foreground">
        Repositories are configured in{' '}
        <Link className="text-primary underline" search={{ section: 'ai-analysis' }} to="/settings">
          AI Analysis
        </Link>
        .
      </p>
      <IndexingCard key={`index:${choice.projectId}`} projectId={choice.projectId} />
      <KnowledgeBaseSettingsCard key={`kb:${choice.projectId}`} projectId={choice.projectId} />
    </div>
  )
}

/* Automatic indexing ------------------------------------------------------- */

const modes = [
  { label: 'Webhook', value: 'webhook' },
  { label: 'Poll', value: 'poll' },
  { label: 'Webhook and poll', value: 'both' },
] as const

type Mode = (typeof modes)[number]['value']

function toConfigForm(value: unknown) {
  const data = isRecord(value) ? value : {}
  const mode = asText(data.mode)
  return {
    enabled: data.enabled === true,
    mainBranch: asText(data.mainBranch) || 'main',
    mode: (mode === 'poll' || mode === 'both' ? mode : 'webhook') as Mode,
    pollIntervalMinutes: String(asNumber(data.pollIntervalMinutes) || 5),
    watchIntervalMinutes: String(asNumber(data.watchIntervalMinutes) || 1),
    watchLocalSources: data.watchLocalSources !== false,
  }
}

function AutoIndexCard() {
  const { apiClient } = useRuntime()
  const config = useQuery({
    queryFn: () => getData(apiClient, '/api/v1/ai/auto-index/config'),
    queryKey: ['ai', 'auto-index', 'config'],
  })
  const status = useQuery({
    queryFn: () => getData(apiClient, '/api/v1/ai/auto-index/status'),
    queryKey: ['ai', 'auto-index', 'status'],
  })

  return (
    <Card data-testid="auto-index-config">
      <CardHeader>
        <CardTitle className="text-base">Automatic indexing</CardTitle>
        <CardDescription>Re-indexes the repositories of the default project after they change.</CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {config.isLoading ? <LoadingState label="Loading the configuration…" /> : null}
        {config.isError ? (
          <ErrorState error={config.error} onRetry={() => void config.refetch()} title="Unable to load the configuration" />
        ) : null}
        {config.isSuccess ? (
          <AutoIndexForm
            reload={async () => {
              const next = await config.refetch()
              await status.refetch()
              return next.data
            }}
            stored={config.data}
          />
        ) : null}
        {status.isError ? (
          <ErrorState error={status.error} onRetry={() => void status.refetch()} title="Unable to load the watcher status" />
        ) : null}
        {status.data ? <WatchStatus onRefresh={() => void status.refetch()} value={status.data} /> : null}
      </CardContent>
    </Card>
  )
}

function AutoIndexForm({ reload, stored }: { reload: () => Promise<unknown>; stored: unknown }) {
  const { apiClient } = useRuntime()
  const [form, setForm] = useState(() => toConfigForm(stored))
  const [notice, setNotice] = useState<Notice>(null)
  const update = (patch: Partial<typeof form>) => {
    setForm((current) => ({ ...current, ...patch }))
    setNotice(null)
  }
  const save = useMutation({
    mutationFn: () =>
      apiClient.put<unknown>('/api/v1/ai/auto-index/config', {
        ...form,
        mainBranch: form.mainBranch.trim() || 'main',
        pollIntervalMinutes: Number(form.pollIntervalMinutes) || 5,
        watchIntervalMinutes: Number(form.watchIntervalMinutes) || 1,
      }),
    onError: (error) => setNotice({ error: true, text: errorMessage(error, 'Failed to save.') }),
    onSuccess: async () => {
      setForm(toConfigForm(await reload()))
      setNotice({ error: false, text: 'Automatic indexing settings saved.' })
    },
  })

  return (
    <form
      className="space-y-4"
      onSubmit={(event) => {
        event.preventDefault()
        save.mutate()
      }}
    >
      <CheckboxField checked={form.enabled} label="Enable automatic indexing" onChange={(enabled) => update({ enabled })} />
      <div className="grid gap-4 md:grid-cols-2">
        <SelectField
          hint={
            form.mode === 'poll'
              ? undefined
              : 'Webhooks also need a webhook secret, which is created through the API.'
          }
          label="Mode"
          onChange={(mode) => update({ mode })}
          options={modes}
          value={form.mode}
        />
        <Field label="Main branch">
          {(id) => <Input id={id} onChange={(event) => update({ mainBranch: event.target.value })} value={form.mainBranch} />}
        </Field>
        <Field label="Poll interval (minutes)">
          {(id) => (
            <Input
              id={id}
              min={1}
              onChange={(event) => update({ pollIntervalMinutes: event.target.value })}
              type="number"
              value={form.pollIntervalMinutes}
            />
          )}
        </Field>
        <Field label="Local folder check interval (minutes)">
          {(id) => (
            <Input
              disabled={!form.watchLocalSources}
              id={id}
              min={1}
              onChange={(event) => update({ watchIntervalMinutes: event.target.value })}
              type="number"
              value={form.watchIntervalMinutes}
            />
          )}
        </Field>
      </div>
      <CheckboxField
        checked={form.watchLocalSources}
        label="Watch local folders for changes"
        onChange={(watchLocalSources) => update({ watchLocalSources })}
      />
      <NoticeAlert notice={notice} />
      <Button disabled={save.isPending} type="submit">
        {save.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : null}
        Save indexing settings
      </Button>
    </form>
  )
}

function WatchStatus({ onRefresh, value }: { onRefresh: () => void; value: unknown }) {
  const data = isRecord(value) && isRecord(value.watchStatus) ? value.watchStatus : {}
  const errors = asTexts(data.watcherErrors)
  const date = (entry: unknown) => (asText(entry) ? new Date(asText(entry)).toLocaleString() : 'none')

  return (
    <div className="space-y-2 rounded-xl border border-border p-4 text-sm" data-testid="auto-index-status">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-medium">Watcher</span>
        <Badge variant={data.active === true ? 'success' : 'secondary'}>{data.active === true ? 'Active' : 'Idle'}</Badge>
        <Button className="ml-auto" onClick={onRefresh} size="sm" type="button" variant="ghost">
          Refresh status
        </Button>
      </div>
      <p className="text-xs text-muted-foreground">
        Last automatic run: {date(data.lastRunAt)}. Next poll: {date(data.nextRunAt)}. Watched folders:{' '}
        {asNumber(data.watchedRepositories)}.
      </p>
      {asText(data.note) ? <p className="text-xs text-muted-foreground">{asText(data.note)}</p> : null}
      {errors.map((error) => (
        <p className="break-words text-xs text-destructive" key={error}>
          {error}
        </p>
      ))}
    </div>
  )
}

/* Knowledge base generation ------------------------------------------------ */

const tones = [
  { label: 'Balanced', value: 'balanced' },
  { label: 'Concise', value: 'concise' },
  { label: 'Detailed', value: 'detailed' },
] as const

type Tone = (typeof tones)[number]['value']

/** What the server uses when no article cap is saved. */
const DEFAULT_ARTICLE_LIMIT = 50

function KnowledgeBaseSettingsCard({ projectId }: { projectId: string }) {
  const { apiClient } = useRuntime()
  const query = useQuery({
    queryFn: async () => {
      const [prompt, tuning] = await Promise.all([
        readSetting(apiClient, 'aiKbGenerationPrompt'),
        readSetting(apiClient, 'aiKbGenerationTuning'),
      ])
      const data = isRecord(tuning) ? tuning : {}
      const tone = asText(data.overviewTone)
      return {
        articleLimit: String(asNumber(data.articleLimit) || DEFAULT_ARTICLE_LIMIT),
        overviewTone: (tone === 'concise' || tone === 'detailed' ? tone : 'balanced') as Tone,
        prompt: asText(prompt),
      }
    },
    queryKey: ['ai', 'kb-settings'],
  })

  return (
    <Card data-testid="kb-generation-settings">
      <CardHeader>
        <CardTitle className="text-base">Knowledge base generation</CardTitle>
        <CardDescription>How articles are written from the source index. The settings apply to every project.</CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {query.isLoading ? <LoadingState label="Loading generation settings…" /> : null}
        {query.isError ? (
          <ErrorState error={query.error} onRetry={() => void query.refetch()} title="Unable to load generation settings" />
        ) : null}
        {query.data ? <KnowledgeBaseSettingsForm initial={query.data} reload={async () => void (await query.refetch())} /> : null}
        <KnowledgeBaseGenerate projectId={projectId} />
      </CardContent>
    </Card>
  )
}

function KnowledgeBaseSettingsForm({
  initial,
  reload,
}: {
  initial: { articleLimit: string; overviewTone: Tone; prompt: string }
  reload: () => Promise<void>
}) {
  const { apiClient } = useRuntime()
  const [form, setForm] = useState(initial)
  const [notice, setNotice] = useState<Notice>(null)
  const update = (patch: Partial<typeof form>) => {
    setForm((current) => ({ ...current, ...patch }))
    setNotice(null)
  }
  const save = useMutation({
    mutationFn: async () => {
      await writeSetting(apiClient, 'aiKbGenerationPrompt', form.prompt)
      await writeSetting(apiClient, 'aiKbGenerationTuning', {
        articleLimit: Math.max(1, Math.min(200, Math.round(Number(form.articleLimit)) || DEFAULT_ARTICLE_LIMIT)),
        overviewTone: form.overviewTone,
      })
    },
    onError: (error) => setNotice({ error: true, text: errorMessage(error, 'Failed to save.') }),
    onSuccess: async () => {
      await reload()
      setNotice({ error: false, text: 'Generation settings saved.' })
    },
  })

  return (
    <form
      className="space-y-4"
      onSubmit={(event) => {
        event.preventDefault()
        save.mutate()
      }}
    >
      <Field hint="Added to the instructions for every generated article." label="Custom prompt">
        {(id) => (
          <Textarea
            id={id}
            onChange={(event) => update({ prompt: event.target.value })}
            placeholder="Audience, tone or sections to emphasise"
            rows={5}
            value={form.prompt}
          />
        )}
      </Field>
      <div className="grid gap-4 md:grid-cols-2">
        <Field hint="Between 1 and 200." label="Article cap">
          {(id) => (
            <Input
              id={id}
              max={200}
              min={1}
              onChange={(event) => update({ articleLimit: event.target.value })}
              type="number"
              value={form.articleLimit}
            />
          )}
        </Field>
        <SelectField
          label="Overview tone"
          onChange={(overviewTone) => update({ overviewTone })}
          options={tones}
          value={form.overviewTone}
        />
      </div>
      <NoticeAlert notice={notice} />
      <Button disabled={save.isPending} type="submit">
        {save.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : null}
        Save generation settings
      </Button>
    </form>
  )
}

function KnowledgeBaseGenerate({ projectId }: { projectId: string }) {
  const { generate, running, status } = useKbGeneration(projectId)
  const current = status.data

  return (
    <div className="space-y-2 border-t border-border pt-4" data-testid="kb-generate">
      <p className="text-sm text-muted-foreground">
        {current
          ? `${current.articleCount} articles in this project.${running ? ` ${current.progressLabel}` : ''}`
          : 'Generate articles from the source index of this project.'}
      </p>
      {current?.status === 'failed' && current.message ? (
        <NoticeAlert notice={{ error: true, text: current.message }} />
      ) : null}
      {generate.isError ? (
        <NoticeAlert notice={{ error: true, text: errorMessage(generate.error, 'Failed to start generation.') }} />
      ) : null}
      <div className="flex flex-wrap items-center gap-3">
        <Button disabled={running} onClick={() => generate.mutate()} type="button" variant="outline">
          {running ? <LoaderCircle className="h-4 w-4 animate-spin" /> : null}
          {running ? 'Generating…' : 'Generate knowledge base'}
        </Button>
        <Link
          className="text-sm text-primary underline"
          params={{ projectId: encodeProjectId(projectId) }}
          search={{}}
          to="/projects/$projectId/knowledge-base"
        >
          Open the knowledge base
        </Link>
      </div>
    </div>
  )
}
