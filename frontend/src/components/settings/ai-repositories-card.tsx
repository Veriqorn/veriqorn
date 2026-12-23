import { useMutation, useQuery } from '@tanstack/react-query'
import { LoaderCircle, Plus, Trash2 } from 'lucide-react'
import { useState } from 'react'

import { EmptyState, ErrorState, LoadingState, type Notice, NoticeAlert } from '@/components/ai/states'
import { Field, SelectField } from '@/components/settings/ai-form-controls'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { asText, errorMessage, postData, readSetting, writeSetting } from '@/features/ai/api'
import {
  emptyRepository,
  repositoryProblem,
  repositorySources,
  type RepositoryAuth,
  type RepositoryForm,
  toRepositoryEntry,
  toRepositoryForms,
} from '@/features/ai/settings-forms'
import { isRecord } from '@/lib/api'
import { DEFAULT_PROJECT_ID } from '@/lib/project-paths'
import { useRuntime } from '@/providers/runtime-provider'

const authOptions: ReadonlyArray<{ label: string; value: RepositoryAuth }> = [
  { label: 'None', value: 'none' },
  { label: 'Access token', value: 'token' },
  { label: 'Username and password', value: 'basic' },
]

/** The system project keeps its list under the setting without a project. */
const settingProject = (projectId: string) => (projectId === DEFAULT_PROJECT_ID ? undefined : projectId)

export function RepositoriesCard({ projectId }: { projectId: string }) {
  const { apiClient } = useRuntime()
  const query = useQuery({
    queryFn: () => readSetting(apiClient, 'aiAnalysisRepositories', settingProject(projectId)),
    queryKey: ['ai', 'repositories', projectId],
  })

  return (
    <Card data-testid="ai-repositories">
      <CardHeader>
        <CardTitle className="text-base">Repositories</CardTitle>
        <CardDescription>
          Source code and tests that are indexed for failure analysis, coverage and the knowledge base.
        </CardDescription>
      </CardHeader>
      <CardContent>
        {query.isLoading ? <LoadingState label="Loading repositories…" /> : null}
        {query.isError ? (
          <ErrorState error={query.error} onRetry={() => void query.refetch()} title="Unable to load repositories" />
        ) : null}
        {query.isSuccess ? (
          <RepositoriesForm
            key={projectId}
            projectId={projectId}
            reload={async () => (await query.refetch()).data}
            stored={query.data}
          />
        ) : null}
      </CardContent>
    </Card>
  )
}

const snapshot = (repositories: RepositoryForm[]) => JSON.stringify(repositories.map(toRepositoryEntry))

function RepositoriesForm({
  projectId,
  reload,
  stored,
}: {
  projectId: string
  reload: () => Promise<unknown>
  stored: unknown
}) {
  const { apiClient } = useRuntime()
  const [saved, setSaved] = useState(() => snapshot(toRepositoryForms(stored)))
  const [repositories, setRepositories] = useState(() => toRepositoryForms(stored))
  const [notice, setNotice] = useState<Notice>(null)
  const dirty = snapshot(repositories) !== saved

  const save = useMutation({
    mutationFn: () =>
      writeSetting(apiClient, 'aiAnalysisRepositories', repositories.map(toRepositoryEntry), settingProject(projectId)),
    onError: (error) => setNotice({ error: true, text: errorMessage(error, 'Failed to save repositories.') }),
    onSuccess: async () => {
      const next = toRepositoryForms(await reload())
      setRepositories(next)
      setSaved(snapshot(next))
      setNotice({ error: false, text: 'Repositories saved. Start indexing to use them.' })
    },
  })

  const update = (key: string, patch: Partial<RepositoryForm>) => {
    setRepositories((current) => current.map((entry) => (entry.key === key ? { ...entry, ...patch } : entry)))
    setNotice(null)
  }

  return (
    <div className="space-y-4">
      {repositories.length === 0 ? (
        <EmptyState>
          No repositories are configured for this project. Add a local folder or a Git repository, save, then start
          indexing.
        </EmptyState>
      ) : null}

      {repositories.map((repository) => (
        <RepositoryRow
          key={repository.key}
          onChange={(patch) => update(repository.key, patch)}
          onRemove={() => {
            setRepositories((current) => current.filter((entry) => entry.key !== repository.key))
            setNotice(null)
          }}
          repository={repository}
        />
      ))}

      <NoticeAlert notice={notice} />
      {dirty && !notice ? (
        <p className="text-sm text-warning">Unsaved changes. Indexing uses the saved repositories.</p>
      ) : null}

      <div className="flex flex-wrap gap-2">
        <Button
          onClick={() => {
            setRepositories((current) => [...current, emptyRepository(current)])
            setNotice(null)
          }}
          type="button"
          variant="outline"
        >
          <Plus className="h-4 w-4" />
          Add repository
        </Button>
        <Button
          disabled={save.isPending || !dirty}
          onClick={() => {
            const problem = repositoryProblem(repositories)
            if (problem) setNotice({ error: true, text: problem })
            else save.mutate()
          }}
          type="button"
        >
          {save.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : null}
          Save repositories
        </Button>
      </div>
    </div>
  )
}

function RepositoryRow({
  onChange,
  onRemove,
  repository,
}: {
  onChange: (patch: Partial<RepositoryForm>) => void
  onRemove: () => void
  repository: RepositoryForm
}) {
  const { apiClient } = useRuntime()
  const local = repository.source === 'local'
  const needsSecret = !local && repository.authType !== 'none'

  const test = useMutation({
    mutationFn: async () => {
      const entry = toRepositoryEntry(repository)
      const data = await postData(apiClient, '/api/v1/ai/repositories/test-connections', entry)
      const result = isRecord(data) ? data : {}
      return { message: asText(result.message), success: result.success === true }
    },
  })

  const change = (patch: Partial<RepositoryForm>) => {
    test.reset()
    onChange(patch)
  }

  return (
    <div className="space-y-3 rounded-xl border border-border p-4" data-testid="ai-repository">
      <div className="grid gap-3 md:grid-cols-2">
        <Field label="Repository ID">
          {(id) => <Input id={id} onChange={(event) => change({ id: event.target.value })} value={repository.id} />}
        </Field>
        <SelectField
          label="Source"
          onChange={(source) => change({ source })}
          options={repositorySources}
          value={repository.source}
        />
        <Field
          className="md:col-span-2"
          hint={
            local
              ? 'A folder inside the server container, below one of the LOCAL_REPOSITORY_ROOTS directories.'
              : 'An HTTPS address. Its host must be listed in OUTBOUND_ALLOWED_HOSTS.'
          }
          label={local ? 'Local path' : 'Repository URL'}
        >
          {(id) => (
            <Input
              id={id}
              onChange={(event) => change({ location: event.target.value })}
              placeholder={local ? '/repositories/my-project' : 'https://github.com/org/repo.git'}
              value={repository.location}
            />
          )}
        </Field>
        <Field label="Branch">
          {(id) => (
            <Input
              id={id}
              onChange={(event) => change({ branch: event.target.value })}
              placeholder={local ? 'Not needed for a folder' : 'Default branch'}
              value={repository.branch}
            />
          )}
        </Field>
        {!local ? (
          <SelectField
            label="Authentication"
            onChange={(authType) => change({ authType, hasSecret: false, secret: '' })}
            options={authOptions}
            value={repository.authType}
          />
        ) : null}
        {needsSecret ? (
          <>
            <Field
              hint={repository.authType === 'token' ? 'Optional. A default is chosen for the Git host.' : undefined}
              label="Username"
            >
              {(id) => (
                <Input
                  id={id}
                  onChange={(event) => change({ authUsername: event.target.value })}
                  value={repository.authUsername}
                />
              )}
            </Field>
            <Field
              hint={
                repository.hasSecret
                  ? 'Saved. Leave empty to keep it. Enter it again after changing the URL or ID, or to test the path.'
                  : undefined
              }
              label={repository.authType === 'token' ? 'Access token' : 'Password'}
            >
              {(id) => (
                <Input
                  autoComplete="new-password"
                  id={id}
                  onChange={(event) => change({ secret: event.target.value })}
                  placeholder={repository.hasSecret ? '••••••••' : ''}
                  type="password"
                  value={repository.secret}
                />
              )}
            </Field>
          </>
        ) : null}
      </div>

      {test.data ? (
        <Alert data-testid="ai-repository-test-result" role="status" variant={test.data.success ? 'success' : 'destructive'}>
          <AlertDescription className="break-words">{test.data.message}</AlertDescription>
        </Alert>
      ) : null}
      {test.isError ? <NoticeAlert notice={{ error: true, text: errorMessage(test.error, 'Path test failed.') }} /> : null}

      <div className="flex flex-wrap gap-2">
        <Button
          disabled={!repository.location.trim() || test.isPending}
          onClick={() => test.mutate()}
          size="sm"
          type="button"
          variant="outline"
        >
          {test.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : null}
          {local ? 'Test path' : 'Test connection'}
        </Button>
        <Button aria-label={`Remove repository ${repository.id}`} onClick={onRemove} size="sm" type="button" variant="ghost">
          <Trash2 className="h-4 w-4" />
          Remove
        </Button>
      </div>
    </div>
  )
}
