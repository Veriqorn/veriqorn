import { LoaderCircle, Send } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'

import { Markdown } from '@/components/ai/markdown'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from '@/components/ui/card'
import { Textarea } from '@/components/ui/textarea'
import { asText, errorMessage } from '@/features/ai/api'
import { readChatStream } from '@/features/ai/chat-stream'
import { isRecord } from '@/lib/api'
import { cn } from '@/lib/utils'
import { useRuntime } from '@/providers/runtime-provider'

interface Message {
  content: string
  role: 'assistant' | 'user'
}

/** The server reads no more of a conversation than this. */
const HISTORY = 12

/**
 * Questions about the articles of a project. The server stores nothing, so the
 * conversation lasts as long as the page.
 */
export function KnowledgeChat({ article, projectId }: { article: string | undefined; projectId: string }) {
  const { apiClient } = useRuntime()
  const [messages, setMessages] = useState<Message[]>([])
  const [draft, setDraft] = useState('')
  /** The answer on its way. */
  const [answer, setAnswer] = useState<null | string>(null)
  const [error, setError] = useState('')
  const stream = useRef<AbortController | null>(null)
  const end = useRef<HTMLDivElement>(null)
  const streaming = answer !== null

  useEffect(() => () => stream.current?.abort(), [])
  useEffect(() => {
    end.current?.scrollIntoView?.({ block: 'nearest' })
  }, [answer, messages.length])

  const send = async () => {
    const content = draft.trim()
    if (!content || stream.current) return

    const controller = new AbortController()
    stream.current = controller
    const conversation: Message[] = [...messages, { content, role: 'user' }]
    setMessages(conversation)
    setDraft('')
    setError('')
    setAnswer('')

    let text = ''
    let failure = ''
    try {
      const response = await apiClient.requestRaw(`/api/v1/projects/${encodeURIComponent(projectId)}/kb/chat-streams`, {
        body: JSON.stringify({ article, messages: conversation.slice(-HISTORY) }),
        headers: { Accept: 'text/event-stream' },
        method: 'POST',
        signal: controller.signal,
      })
      if (!response.ok) {
        const body: unknown = await response.json().catch(() => null)
        const reason = isRecord(body) && isRecord(body.error) ? body.error : body
        throw new Error((isRecord(reason) && asText(reason.message)) || `The server answered ${response.status}.`)
      }
      await readChatStream(response, (event) => {
        if (event.type === 'chunk') {
          text += event.content
          setAnswer(text)
        } else if (event.type === 'error') {
          failure = event.message
        }
      })
      if (!failure && !text) failure = 'The model sent an empty answer.'
    } catch (caught) {
      failure = errorMessage(caught, 'The answer failed.')
    }
    if (controller.signal.aborted) return
    stream.current = null
    setAnswer(null)
    if (failure) {
      // The question goes back into the field, to be sent again.
      setMessages(messages)
      setDraft(content)
      setError(failure)
    } else {
      setMessages([...conversation, { content: text, role: 'assistant' }])
    }
  }

  return (
    <Card data-testid="kb-chat">
      <CardHeader className="flex-row items-start justify-between gap-3 space-y-0">
        <div className="space-y-1.5">
          <CardTitle className="text-base">Ask the knowledge base</CardTitle>
          <CardDescription>Answers come from the articles of this project. The conversation is not saved.</CardDescription>
        </div>
        {messages.length > 0 ? (
          <Button disabled={streaming} onClick={() => setMessages([])} size="sm" type="button" variant="ghost">
            Clear
          </Button>
        ) : null}
      </CardHeader>
      <CardContent className="space-y-3">
        {messages.length > 0 ? (
          <div aria-live="polite" className="max-h-[50vh] space-y-3 overflow-y-auto">
            {messages.map((message, index) => (
              <Bubble key={index} message={message} />
            ))}
            {answer ? <Bubble message={{ content: answer, role: 'assistant' }} /> : null}
            {answer === '' ? <p className="text-sm text-muted-foreground">Generating response…</p> : null}
            <div ref={end} />
          </div>
        ) : null}
        {error ? (
          <Alert variant="destructive">
            <AlertDescription className="break-words">{error}</AlertDescription>
          </Alert>
        ) : null}
        <form
          className="flex items-end gap-2"
          onSubmit={(event) => {
            event.preventDefault()
            void send()
          }}
        >
          <Textarea
            aria-label="Question about the knowledge base"
            className="max-h-48 min-h-[60px] flex-1 resize-y"
            disabled={streaming}
            maxLength={8000}
            onChange={(event) => setDraft(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing) {
                event.preventDefault()
                void send()
              }
            }}
            placeholder="How does this part of the project work?"
            value={draft}
          />
          <Button disabled={streaming || !draft.trim()} type="submit">
            {streaming ? <LoaderCircle className="h-4 w-4 animate-spin" /> : <Send className="h-4 w-4" />}
            Send
          </Button>
        </form>
      </CardContent>
    </Card>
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
