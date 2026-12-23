import { isRecord } from '@/lib/api'

export type ChatStreamEvent =
  | { content: string; type: 'chunk' }
  | { message: string; type: 'error' }
  | { type: 'done' }

/** Reads server-sent events from text that arrives in arbitrary pieces. */
export function createChatEventParser(onEvent: (event: ChatStreamEvent) => void) {
  let buffer = ''

  const emit = (frame: string) => {
    const data = frame
      .split('\n')
      .filter((line) => line.startsWith('data:'))
      .map((line) => line.slice(5).trimStart())
      .join('\n')
    if (!data) return
    let payload: unknown
    try {
      payload = JSON.parse(data)
    } catch {
      return
    }
    if (!isRecord(payload)) return
    if (payload.type === 'chunk' && typeof payload.content === 'string') {
      onEvent({ content: payload.content, type: 'chunk' })
    } else if (payload.type === 'error') {
      onEvent({
        message: typeof payload.message === 'string' && payload.message ? payload.message : 'The answer failed.',
        type: 'error',
      })
    } else if (payload.type === 'done') {
      onEvent({ type: 'done' })
    }
  }

  return (text: string) => {
    buffer = (buffer + text).replace(/\r\n/g, '\n')
    let end = buffer.indexOf('\n\n')
    while (end !== -1) {
      emit(buffer.slice(0, end))
      buffer = buffer.slice(end + 2)
      end = buffer.indexOf('\n\n')
    }
  }
}

export async function readChatStream(response: Response, onEvent: (event: ChatStreamEvent) => void) {
  if (!response.body) throw new Error('The server sent no answer.')
  const reader = response.body.getReader()
  const decoder = new TextDecoder()
  let finished = false
  const push = createChatEventParser((event) => {
    if (event.type !== 'chunk') finished = true
    onEvent(event)
  })

  for (;;) {
    const { done, value } = await reader.read()
    if (done) break
    push(decoder.decode(value, { stream: true }))
  }

  if (!finished) throw new Error('The connection closed before the answer was complete.')
}
