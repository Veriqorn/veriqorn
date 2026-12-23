import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { createRoute, Link } from '@tanstack/react-router'
import { LoaderCircle, MessageSquarePlus, Send, Trash2 } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'

import { Markdown } from '@/components/ai/markdown'
import { ErrorState, LoadingState } from '@/components/ai/states'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Textarea } from '@/components/ui/textarea'
import { asNumber, asRecords, asText, errorMessage, getData, postData, readSetting } from '@/features/ai/api'
import { readChatStream } from '@/features/ai/chat-stream'
import { isLlmConfigured } from '@/features/ai/settings-forms'
import { isRecord } from '@/lib/api'
import { cn } from '@/lib/utils'
import { useAuth } from '@/providers/auth-provider'
import { useRuntime } from '@/providers/runtime-provider'
import { authedRoute } from '@/routes/authed'

export const codeChatRoute = createRoute({
  component: CodeChatPage,
  getParentRoute: () => authedRoute,
  path: 'code-chat',
})

const CONVERSATIONS = '/api/v1/chat/conversations'
const conversationsKey = ['ai', 'chat', 'conversations']
const messagesKey = (id: number) => ['ai', 'chat', 'messages', id]

interface Message {
  content: string
  id: number
  role: 'assistant' | 'user'
}

const without = <T,>(record: Record<number, T>, id: number) =>
  Object.fromEntries(Object.entries(record).filter(([key]) => Number(key) !== id)) as Record<number, T>

const parseMessages = (value: unknown): Message[] =>
  asRecords(value)
    .filter((entry) => entry.role === 'user' || entry.role === 'assistant')
    .map((entry) => ({ content: asText(entry.content), id: asNumber(entry.id), role: entry.role as Message['role'] }))

export function CodeChatPage() {
  const { apiClient } = useRuntime()
  const { user } = useAuth()
  const queryClient = useQueryClient()
  const isAdmin = user?.role === 'admin'
  const [activeId, setActiveId] = useState<null | number>(null)
  const [draft, setDraft] = useState('')
  /** The answer on its way, and why the last one failed, per conversation. */
  const [answers, setAnswers] = useState<Record<number, { content: string }>>({})
  const [errors, setErrors] = useState<Record<number, string>>({})
  const streams = useRef(new Map<number, AbortController>())
  const messagesEnd = useRef<HTMLDivElement>(null)

  // Only administrators may read the connection, to be told that it is missing.
  const connection = useQuery({
    enabled: isAdmin,
    queryFn: () => readSetting(apiClient, 'aiLlmConnection'),
    queryKey: ['ai', 'llm-connection'],
  })
  const conversations = useQuery({
    queryFn: async () =>
      asRecords(await getData(apiClient, CONVERSATIONS)).map((entry) => ({
        id: asNumber(entry.id),
        title: asText(entry.title),
        updatedAt: asText(entry.updatedAt),
      })),
    queryKey: conversationsKey,
  })
  const messages = useQuery({
    enabled: activeId !== null,
    queryFn: async () => parseMessages(await getData(apiClient, `${CONVERSATIONS}/${activeId}/messages`)),
    queryKey: messagesKey(activeId ?? 0),
  })

  const create = useMutation({
    mutationFn: async () => {
      const data = await postData(apiClient, CONVERSATIONS)
      return isRecord(data) ? asNumber(data.id) : 0
    },
    onSuccess: async (id) => {
      await queryClient.invalidateQueries({ queryKey: conversationsKey })
      if (id) setActiveId(id)
    },
  })
  const remove = useMutation({
    mutationFn: async (id: number) => {
      streams.current.get(id)?.abort()
      await apiClient.delete<unknown>(`${CONVERSATIONS}/${id}`)
      return id
    },
    onSuccess: async (id) => {
      setActiveId((current) => (current === id ? null : current))
      queryClient.removeQueries({ queryKey: messagesKey(id) })
      await queryClient.invalidateQueries({ queryKey: conversationsKey })
    },
  })

  useEffect(() => {
    const active = streams.current
    return () => active.forEach((controller) => controller.abort())
  }, [])

  const answer = activeId === null ? undefined : answers[activeId]
  const streaming = Boolean(answer)
  const list = messages.data ?? []

  useEffect(() => {
    messagesEnd.current?.scrollIntoView?.({ block: 'nearest' })
  }, [answer?.content, list.length])

  const send = async () => {
    const id = activeId
    const content = draft.trim()
    if (id === null || !content || streams.current.has(id)) return

    const controller = new AbortController()
    streams.current.set(id, controller)
    setDraft('')
    setErrors((current) => without(current, id))
    setAnswers((current) => ({ ...current, [id]: { content: '' } }))
    await queryClient.cancelQueries({ queryKey: messagesKey(id) })
    queryClient.setQueryData<Message[]>(messagesKey(id), (old = []) => [
      ...old,
      { content, id: -Date.now(), role: 'user' },
    ])

    try {
      const response = await apiClient.requestRaw(`${CONVERSATIONS}/${id}/message-streams`, {
        body: JSON.stringify({ content }),
        headers: { Accept: 'text/event-stream' },
        method: 'POST',
        signal: controller.signal,
      })
      if (!response.ok) {
        const body: unknown = await response.json().catch(() => null)
        const error = isRecord(body) && isRecord(body.error) ? body.error : body
        throw new Error((isRecord(error) && asText(error.message)) || `The server answered ${response.status}.`)
      }
      let text = ''
      await readChatStream(response, (event) => {
        if (event.type === 'chunk') {
          text += event.content
          setAnswers((current) => ({ ...current, [id]: { content: text } }))
        } else if (event.type === 'error') {
          setErrors((current) => ({ ...current, [id]: event.message }))
        }
      })
    } catch (error) {
      if (!controller.signal.aborted) {
        setErrors((current) => ({ ...current, [id]: errorMessage(error, 'The answer failed.') }))
      }
    } finally {
      streams.current.delete(id)
      // Read what was saved before the partial answer leaves the screen.
      if (!controller.signal.aborted) {
        await queryClient.invalidateQueries({ queryKey: messagesKey(id) })
        await queryClient.invalidateQueries({ queryKey: conversationsKey })
      }
      setAnswers((current) => without(current, id))
    }
  }

  return (
    <div className="space-y-4" data-testid="code-chat-page">
      {isAdmin && connection.isSuccess && !isLlmConfigured(connection.data) ? (
        <Alert variant="warning">
          <AlertDescription>
            No language model is configured, so questions cannot be answered.{' '}
            <Link className="underline" search={{ section: 'ai-analysis' }} to="/settings">
              Configure the AI connection
            </Link>
          </AlertDescription>
        </Alert>
      ) : null}

      <div className="grid gap-4 lg:grid-cols-[280px_1fr]">
        <Card className="flex flex-col lg:h-[calc(100vh-11rem)]">
          <CardHeader className="flex-row items-center justify-between gap-2 space-y-0">
            <CardTitle className="text-base">Conversations</CardTitle>
            <Button disabled={create.isPending} onClick={() => create.mutate()} size="sm" type="button" variant="outline">
              <MessageSquarePlus className="h-4 w-4" />
              New
            </Button>
          </CardHeader>
          <CardContent className="max-h-56 flex-1 space-y-1 overflow-y-auto lg:max-h-none">
            {conversations.isLoading ? <LoadingState /> : null}
            {conversations.isError ? (
              <ErrorState
                error={conversations.error}
                onRetry={() => void conversations.refetch()}
                title="Unable to load conversations"
              />
            ) : null}
            {create.isError ? (
              <p className="text-sm text-destructive">{errorMessage(create.error, 'Failed to start a conversation.')}</p>
            ) : null}
            {remove.isError ? (
              <p className="text-sm text-destructive">{errorMessage(remove.error, 'Failed to delete.')}</p>
            ) : null}
            {conversations.data?.length === 0 ? (
              <p className="text-sm text-muted-foreground">No conversations yet. Start a new one.</p>
            ) : null}
            {conversations.data?.map((conversation) => {
              const title = conversation.title || `Chat ${conversation.id}`
              return (
                <div
                  className={cn('flex items-center gap-1 rounded-lg', activeId === conversation.id && 'bg-secondary')}
                  data-testid="chat-conversation"
                  key={conversation.id}
                >
                  <button
                    aria-current={activeId === conversation.id}
                    className="min-w-0 flex-1 rounded-lg px-3 py-2 text-left hover:bg-secondary"
                    onClick={() => setActiveId(conversation.id)}
                    type="button"
                  >
                    <span className="block truncate text-sm">{title}</span>
                    {conversation.updatedAt ? (
                      <span className="block text-xs text-muted-foreground">
                        {new Date(conversation.updatedAt).toLocaleString()}
                      </span>
                    ) : null}
                  </button>
                  <Button
                    aria-label={`Delete ${title}`}
                    disabled={remove.isPending}
                    onClick={() => remove.mutate(conversation.id)}
                    size="icon"
                    type="button"
                    variant="ghost"
                  >
                    <Trash2 className="h-4 w-4" />
                  </Button>
                </div>
              )
            })}
          </CardContent>
        </Card>

        <Card className="flex h-[70vh] min-w-0 flex-col lg:h-[calc(100vh-11rem)]">
          <CardHeader>
            <CardTitle className="text-base">Ask about your code</CardTitle>
            <p className="text-sm text-muted-foreground">
              Ask the configured language model about code, failures and stack traces. Paste what it should look at.
              Conversations are private to you.
            </p>
          </CardHeader>
          <CardContent className="flex min-h-0 flex-1 flex-col gap-3">
            <div aria-live="polite" className="min-h-0 flex-1 space-y-3 overflow-y-auto">
              {activeId === null ? (
                <p className="text-sm text-muted-foreground">Select or create a conversation to start chatting.</p>
              ) : messages.isLoading ? (
                <LoadingState label="Loading messages…" />
              ) : messages.isError ? (
                <ErrorState error={messages.error} onRetry={() => void messages.refetch()} title="Unable to load messages" />
              ) : list.length === 0 && !streaming ? (
                <p className="text-sm text-muted-foreground">This conversation has no messages yet. Send one below.</p>
              ) : (
                list.map((message) => <Bubble key={message.id} message={message} />)
              )}
              {answer?.content ? <Bubble message={{ content: answer.content, id: 0, role: 'assistant' }} /> : null}
              {streaming && !answer?.content ? <LoadingState label="Generating response…" /> : null}
              <div ref={messagesEnd} />
            </div>

            {activeId !== null && errors[activeId] ? (
              <Alert variant="destructive">
                <AlertDescription className="break-words">{errors[activeId]}</AlertDescription>
              </Alert>
            ) : null}

            <form
              className="flex items-end gap-2 border-t border-border pt-3"
              onSubmit={(event) => {
                event.preventDefault()
                void send()
              }}
            >
              <Textarea
                aria-label="Message"
                className="max-h-48 min-h-[64px] flex-1 resize-y"
                disabled={activeId === null || streaming}
                maxLength={8000}
                onChange={(event) => setDraft(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing) {
                    event.preventDefault()
                    void send()
                  }
                }}
                placeholder={activeId === null ? 'Create a conversation first…' : 'Ask about a failure, stack trace, or code path…'}
                value={draft}
              />
              <Button disabled={activeId === null || streaming || !draft.trim()} type="submit">
                {streaming ? <LoaderCircle className="h-4 w-4 animate-spin" /> : <Send className="h-4 w-4" />}
                Send
              </Button>
            </form>
          </CardContent>
        </Card>
      </div>
    </div>
  )
}

function Bubble({ message }: { message: Message }) {
  const own = message.role === 'user'
  return (
    <div className={cn('flex', own && 'justify-end')} data-testid={`chat-message-${message.role}`}>
      <div className={cn('min-w-0 max-w-[85%] rounded-xl border border-border px-4 py-3', own ? 'bg-secondary' : 'bg-card')}>
        <p className="mb-1 text-xs font-semibold text-muted-foreground">{own ? 'You' : 'Veriqorn AI'}</p>
        {own ? (
          <p className="whitespace-pre-wrap break-words text-sm">{message.content}</p>
        ) : (
          <Markdown content={message.content} />
        )}
      </div>
    </div>
  )
}
