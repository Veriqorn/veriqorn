import { useMutation, useQuery } from '@tanstack/react-query'
import { LoaderCircle, Plus, Trash2 } from 'lucide-react'
import { useState } from 'react'

import { EmptyState, ErrorState, LoadingState, type Notice, NoticeAlert } from '@/components/ai/states'
import { CheckboxField, Field, SelectField } from '@/components/settings/ai-form-controls'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { asNumber, asText, errorMessage, postData, readSetting, writeSetting } from '@/features/ai/api'
import { type ConnectorForm, toConnectorEntry, toConnectorForms } from '@/features/ai/settings-forms'
import { isRecord } from '@/lib/api'
import { useRuntime } from '@/providers/runtime-provider'

const connectorTypes = [
  { label: 'Sentry', value: 'sentry' },
  { label: 'Kibana', value: 'kibana' },
  { label: 'Grafana', value: 'grafana' },
] as const

export function ConnectorsCard() {
  const { apiClient } = useRuntime()
  const query = useQuery({
    queryFn: () => readSetting(apiClient, 'aiConnectors'),
    queryKey: ['ai', 'connectors'],
  })

  return (
    <Card data-testid="ai-connectors">
      <CardHeader>
        <CardTitle className="text-base">Evidence connectors</CardTitle>
        <CardDescription>Sentry, Kibana or Grafana sources that add evidence to failure analysis.</CardDescription>
      </CardHeader>
      <CardContent>
        {query.isLoading ? <LoadingState label="Loading connectors…" /> : null}
        {query.isError ? (
          <ErrorState error={query.error} onRetry={() => void query.refetch()} title="Unable to load connectors" />
        ) : null}
        {query.isSuccess ? <ConnectorsForm reload={async () => (await query.refetch()).data} stored={query.data} /> : null}
      </CardContent>
    </Card>
  )
}

function ConnectorsForm({ reload, stored }: { reload: () => Promise<unknown>; stored: unknown }) {
  const { apiClient } = useRuntime()
  const [connectors, setConnectors] = useState(() => toConnectorForms(stored))
  const [notice, setNotice] = useState<Notice>(null)

  const save = useMutation({
    mutationFn: () => writeSetting(apiClient, 'aiConnectors', connectors.map(toConnectorEntry)),
    onError: (error) => setNotice({ error: true, text: errorMessage(error, 'Failed to save connectors.') }),
    onSuccess: async () => {
      setConnectors(toConnectorForms(await reload()))
      setNotice({ error: false, text: 'Evidence connectors saved.' })
    },
  })

  const update = (id: string, patch: Partial<ConnectorForm>) => {
    setConnectors((current) => current.map((entry) => (entry.id === id ? { ...entry, ...patch } : entry)))
    setNotice(null)
  }

  return (
    <div className="space-y-4">
      {connectors.length === 0 ? (
        <EmptyState>No connectors are configured. They are optional.</EmptyState>
      ) : null}

      {connectors.map((connector) => (
        <ConnectorRow
          connector={connector}
          key={connector.id}
          onChange={(patch) => update(connector.id, patch)}
          onRemove={() => {
            setConnectors((current) => current.filter((entry) => entry.id !== connector.id))
            setNotice(null)
          }}
        />
      ))}

      <NoticeAlert notice={notice} />

      <div className="flex flex-wrap gap-2">
        <Button
          onClick={() => {
            setConnectors((current) => [
              ...current,
              {
                enabled: true,
                hasToken: false,
                id: `connector-${Date.now()}`,
                name: `Connector ${current.length + 1}`,
                query: '',
                stored: {},
                token: '',
                type: 'sentry',
                url: '',
              },
            ])
            setNotice(null)
          }}
          type="button"
          variant="outline"
        >
          <Plus className="h-4 w-4" />
          Add connector
        </Button>
        <Button
          disabled={save.isPending}
          onClick={() => {
            const incomplete = connectors.find((entry) => !entry.url.trim() || !entry.name.trim())
            if (incomplete) setNotice({ error: true, text: 'Every connector needs a name and a URL.' })
            else save.mutate()
          }}
          type="button"
        >
          {save.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : null}
          Save connectors
        </Button>
      </div>
    </div>
  )
}

function ConnectorRow({
  connector,
  onChange,
  onRemove,
}: {
  connector: ConnectorForm
  onChange: (patch: Partial<ConnectorForm>) => void
  onRemove: () => void
}) {
  const { apiClient } = useRuntime()
  const test = useMutation({
    mutationFn: async () => {
      const data = await postData(apiClient, '/api/v1/ai/connectors/test-runs', {
        authToken: connector.token || undefined,
        type: connector.type,
        url: connector.url.trim(),
      })
      const result = isRecord(data) ? data : {}
      return {
        latencyMs: asNumber(result.latencyMs),
        message: asText(result.message),
        success: result.success === true,
      }
    },
  })

  const change = (patch: Partial<ConnectorForm>) => {
    test.reset()
    onChange(patch)
  }

  return (
    <div className="space-y-3 rounded-xl border border-border p-4" data-testid="ai-connector">
      <div className="grid gap-3 md:grid-cols-2">
        <Field label="Name">
          {(id) => <Input id={id} onChange={(event) => change({ name: event.target.value })} value={connector.name} />}
        </Field>
        <SelectField label="Type" onChange={(type) => change({ type })} options={connectorTypes} value={connector.type} />
        <Field className="md:col-span-2" label="URL">
          {(id) => (
            <Input
              id={id}
              onChange={(event) => change({ url: event.target.value })}
              placeholder="https://…"
              value={connector.url}
            />
          )}
        </Field>
        <Field
          hint={connector.hasToken ? 'Saved. Leave empty to keep it. The test uses only a token typed here.' : undefined}
          label="Auth token"
        >
          {(id) => (
            <Input
              autoComplete="new-password"
              id={id}
              onChange={(event) => change({ token: event.target.value })}
              placeholder={connector.hasToken ? '••••••••' : ''}
              type="password"
              value={connector.token}
            />
          )}
        </Field>
        <Field label="Query">
          {(id) => (
            <Input
              id={id}
              onChange={(event) => change({ query: event.target.value })}
              placeholder="Optional"
              value={connector.query}
            />
          )}
        </Field>
      </div>

      <CheckboxField checked={connector.enabled} label="Enabled" onChange={(enabled) => change({ enabled })} />

      {test.data ? (
        <Alert role="status" variant={test.data.success ? 'success' : 'destructive'}>
          <AlertDescription className="break-words">
            {test.data.message || (test.data.success ? 'Connector reachable.' : 'Connector test failed.')}
            {test.data.latencyMs ? ` (${test.data.latencyMs} ms)` : ''}
          </AlertDescription>
        </Alert>
      ) : null}
      {test.isError ? <NoticeAlert notice={{ error: true, text: errorMessage(test.error, 'Connector test failed.') }} /> : null}

      <div className="flex flex-wrap gap-2">
        <Button
          disabled={!connector.url.trim() || test.isPending}
          onClick={() => test.mutate()}
          size="sm"
          type="button"
          variant="outline"
        >
          {test.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : null}
          Test connector
        </Button>
        <Button aria-label={`Remove connector ${connector.name}`} onClick={onRemove} size="sm" type="button" variant="ghost">
          <Trash2 className="h-4 w-4" />
          Remove
        </Button>
      </div>
    </div>
  )
}
