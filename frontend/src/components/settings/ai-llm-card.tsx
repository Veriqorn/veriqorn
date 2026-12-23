import { useMutation, useQuery } from '@tanstack/react-query'
import { LoaderCircle } from 'lucide-react'
import { useState } from 'react'

import { ErrorState, LoadingState, type Notice, NoticeAlert } from '@/components/ai/states'
import { CheckboxField, Field, SelectField } from '@/components/settings/ai-form-controls'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { asNumber, asText, errorMessage, postData, readSetting, writeSetting } from '@/features/ai/api'
import {
  endpointPlaceholder,
  isLlmConfigured,
  llmProviders,
  reasoningEfforts,
  requiresEndpoint,
  supportsReasoningEffort,
  toLlmForm,
  toLlmPayload,
} from '@/features/ai/settings-forms'
import { isRecord } from '@/lib/api'
import { useRuntime } from '@/providers/runtime-provider'

export const LLM_QUERY_KEY = ['ai', 'llm-connection'] as const

const effortOptions = [
  { label: 'Provider default', value: 'default' },
  ...reasoningEfforts.map((effort) => ({ label: effort, value: effort })),
]

export function LlmConnectionCard() {
  const { apiClient } = useRuntime()
  const query = useQuery({
    queryFn: () => readSetting(apiClient, 'aiLlmConnection'),
    queryKey: LLM_QUERY_KEY,
  })

  return (
    <Card data-testid="ai-llm-connection">
      <CardHeader>
        <div className="flex flex-wrap items-center justify-between gap-2">
          <CardTitle className="text-base">Language model connection</CardTitle>
          {query.isSuccess ? (
            <Badge variant={isLlmConfigured(query.data) ? 'success' : 'warning'}>
              {isLlmConfigured(query.data) ? 'Configured' : 'Not configured'}
            </Badge>
          ) : null}
        </div>
        <CardDescription>Used for failure analysis, follow-up questions, knowledge base articles and questions about them.</CardDescription>
      </CardHeader>
      <CardContent>
        {query.isLoading ? <LoadingState label="Loading the AI connection…" /> : null}
        {query.isError ? (
          <ErrorState error={query.error} onRetry={() => void query.refetch()} title="Unable to load the AI connection" />
        ) : null}
        {query.isSuccess ? <LlmConnectionForm stored={query.data} reload={async () => (await query.refetch()).data} /> : null}
      </CardContent>
    </Card>
  )
}

function LlmConnectionForm({ reload, stored }: { reload: () => Promise<unknown>; stored: unknown }) {
  const { apiClient } = useRuntime()
  const [form, setForm] = useState(() => toLlmForm(stored))
  const [notice, setNotice] = useState<Notice>(null)

  const update = (patch: Partial<typeof form>) => {
    setForm((current) => ({ ...current, ...patch }))
    setNotice(null)
    test.reset()
  }

  const save = useMutation({
    mutationFn: () => writeSetting(apiClient, 'aiLlmConnection', toLlmPayload(form)),
    onError: (error) => setNotice({ error: true, text: errorMessage(error, 'Failed to save the AI connection.') }),
    onSuccess: async () => {
      setForm(toLlmForm(await reload()))
      setNotice({ error: false, text: 'AI connection saved.' })
    },
  })

  const test = useMutation({
    mutationFn: async () => {
      const data = await postData(apiClient, '/api/v1/ai/llm/test-connections', toLlmPayload(form))
      const result = isRecord(data) ? data : {}
      return {
        latencyMs: asNumber(result.latencyMs),
        message: asText(result.message),
        model: asText(result.model),
        success: result.success === true,
      }
    },
  })

  const incomplete = !form.model.trim() || (requiresEndpoint(form.provider) && !form.endpointUrl.trim())
  const busy = save.isPending || test.isPending

  return (
    <form
      className="space-y-4"
      onSubmit={(event) => {
        event.preventDefault()
        if (!incomplete && !busy) {
          setNotice(null)
          save.mutate()
        }
      }}
    >
      {!isLlmConfigured(stored) ? (
        <Alert variant="warning">
          <AlertDescription>
            No language model is configured. Failure analysis falls back to repository evidence only, and questions about
            failures and the knowledge base are not answered until a connection is saved.
          </AlertDescription>
        </Alert>
      ) : null}

      <div className="grid gap-4 md:grid-cols-2">
        <SelectField
          label="Provider"
          onChange={(provider) => update({ provider })}
          options={llmProviders}
          value={form.provider}
        />
        <Field label="Model">
          {(id) => (
            <Input id={id} onChange={(event) => update({ model: event.target.value })} placeholder="Model name" value={form.model} />
          )}
        </Field>
        {supportsReasoningEffort(form.provider) ? (
          <SelectField
            label="Reasoning effort"
            onChange={(value) => update({ reasoningEffort: value === 'default' ? '' : value })}
            options={effortOptions}
            value={(form.reasoningEffort || 'default') as string}
          />
        ) : null}
        <Field
          hint={form.hasApiKey ? 'A key is saved. Leave this empty to keep it; it is kept only for the same provider and URL.' : 'Local servers usually need no key.'}
          label="API key"
        >
          {(id) => (
            <Input
              autoComplete="new-password"
              disabled={form.removeApiKey}
              id={id}
              onChange={(event) => update({ apiKey: event.target.value })}
              placeholder={form.hasApiKey ? '••••••••' : ''}
              type="password"
              value={form.apiKey}
            />
          )}
        </Field>
        <Field
          className="md:col-span-2"
          hint="The server only calls hosts listed in OUTBOUND_ALLOWED_HOSTS. A model on a private address, such as http://host.docker.internal:1234 on the Docker host, must also be listed in OUTBOUND_PRIVATE_ALLOWED_ORIGINS."
          label="Endpoint URL"
        >
          {(id) => (
            <Input
              id={id}
              onChange={(event) => update({ endpointUrl: event.target.value })}
              placeholder={endpointPlaceholder[form.provider]}
              value={form.endpointUrl}
            />
          )}
        </Field>
      </div>

      {form.hasApiKey ? (
        <CheckboxField
          checked={form.removeApiKey}
          label="Remove the saved API key"
          onChange={(removeApiKey) => update({ apiKey: '', removeApiKey })}
        />
      ) : null}

      <NoticeAlert notice={notice} />
      {test.data ? (
        <Alert data-testid="ai-llm-test-result" role="status" variant={test.data.success ? 'success' : 'destructive'}>
          <AlertDescription className="break-words">
            {test.data.message || (test.data.success ? 'Connection successful.' : 'Connection failed.')}
            {test.data.success && test.data.model ? ` Model: ${test.data.model}.` : ''}
            {test.data.latencyMs ? ` (${test.data.latencyMs} ms)` : ''}
          </AlertDescription>
        </Alert>
      ) : null}
      {test.isError ? (
        <NoticeAlert notice={{ error: true, text: errorMessage(test.error, 'Failed to test the connection.') }} />
      ) : null}

      <div className="flex flex-wrap gap-2">
        <Button disabled={incomplete || busy} type="submit">
          {save.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : null}
          Save AI settings
        </Button>
        <Button
          disabled={incomplete || busy}
          onClick={() => {
            setNotice(null)
            test.mutate()
          }}
          type="button"
          variant="outline"
        >
          {test.isPending ? <LoaderCircle className="h-4 w-4 animate-spin" /> : null}
          {test.isPending ? 'Testing…' : 'Test connection'}
        </Button>
      </div>
    </form>
  )
}
