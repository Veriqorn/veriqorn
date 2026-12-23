/**
 * Renders the Markdown that generated articles and model answers use. It builds
 * React elements only, so no text from the server is ever read as HTML.
 */
import type { ReactNode } from 'react'

const INLINE = /(`[^`\n]+`|\*\*[^*\n]+\*\*|\*[^*\s][^*\n]*\*|\[[^\]\n]+\]\([^)\s]+\))/

function inline(text: string): ReactNode[] {
  return text.split(INLINE).map((part, index) => {
    if (index % 2 === 0) return part
    if (part.startsWith('`')) {
      return (
        <code className="rounded bg-secondary px-1 py-0.5 font-mono text-[0.85em]" key={index}>
          {part.slice(1, -1)}
        </code>
      )
    }
    if (part.startsWith('**')) return <strong key={index}>{inline(part.slice(2, -2))}</strong>
    if (part.startsWith('*')) return <em key={index}>{inline(part.slice(1, -1))}</em>
    const link = /^\[([^\]]+)\]\(([^)]+)\)$/.exec(part)
    if (link && /^https?:\/\//i.test(link[2]!)) {
      return (
        <a className="text-primary underline" href={link[2]} key={index} rel="noreferrer" target="_blank">
          {link[1]}
        </a>
      )
    }
    return part
  })
}

const BULLET = /^\s*[-*+]\s+/
const NUMBERED = /^\s*\d+[.)]\s+/
const HEADING = /^(#{1,6})\s+(.*)$/
const FENCE = /^\s*```/
const RULE = /^\s*(-{3,}|\*{3,}|_{3,})\s*$/
const TABLE_DIVIDER = /^\s*\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)*\|?\s*$/

const startsBlock = (line: string) =>
  HEADING.test(line) || FENCE.test(line) || BULLET.test(line) || NUMBERED.test(line) || RULE.test(line) || line.startsWith('>')

const cells = (line: string) =>
  line
    .trim()
    .replace(/^\||\|$/g, '')
    .split('|')
    .map((cell) => cell.trim())

const headingClass = [
  'text-xl font-semibold',
  'text-lg font-semibold',
  'text-base font-semibold',
  'text-sm font-semibold',
  'text-sm font-semibold',
  'text-sm font-semibold',
]

function blocks(source: string): ReactNode[] {
  const lines = source.replace(/\r\n/g, '\n').split('\n')
  const result: ReactNode[] = []
  let index = 0

  const take = (matches: (line: string) => boolean) => {
    const taken: string[] = []
    while (index < lines.length && matches(lines[index]!)) taken.push(lines[index++]!)
    return taken
  }

  const list = (marker: RegExp, ordered: boolean) => {
    const items: string[] = []
    while (index < lines.length) {
      const line = lines[index]!
      if (marker.test(line)) items.push(line.replace(marker, ''))
      else if (/^\s{2,}\S/.test(line) && items.length) items[items.length - 1] += ` ${line.trim()}`
      else break
      index += 1
    }
    const Tag = ordered ? 'ol' : 'ul'
    result.push(
      <Tag className={`${ordered ? 'list-decimal' : 'list-disc'} space-y-1 pl-5`} key={result.length}>
        {items.map((item, position) => (
          <li key={position}>{inline(item)}</li>
        ))}
      </Tag>,
    )
  }

  while (index < lines.length) {
    const line = lines[index]!
    const heading = HEADING.exec(line)

    if (!line.trim()) {
      index += 1
    } else if (FENCE.test(line)) {
      index += 1
      const code = take((next) => !FENCE.test(next))
      index += 1
      result.push(
        <pre className="overflow-x-auto rounded-lg bg-secondary p-3 font-mono text-xs leading-5" key={result.length}>
          <code>{code.join('\n')}</code>
        </pre>,
      )
    } else if (heading) {
      index += 1
      const level = heading[1]!.length
      const Tag = `h${Math.min(6, level + 1)}` as 'h2'
      result.push(
        <Tag className={`${headingClass[level - 1]} pt-2`} key={result.length}>
          {inline(heading[2]!)}
        </Tag>,
      )
    } else if (RULE.test(line)) {
      index += 1
      result.push(<hr className="border-border" key={result.length} />)
    } else if (BULLET.test(line)) {
      list(BULLET, false)
    } else if (NUMBERED.test(line)) {
      list(NUMBERED, true)
    } else if (line.startsWith('>')) {
      const quote = take((next) => next.startsWith('>')).map((next) => next.replace(/^>\s?/, ''))
      result.push(
        <blockquote className="border-l-2 border-border pl-3 text-muted-foreground" key={result.length}>
          {inline(quote.join(' '))}
        </blockquote>,
      )
    } else if (line.includes('|') && TABLE_DIVIDER.test(lines[index + 1] ?? '')) {
      const head = cells(line)
      index += 2
      const rows = take((next) => next.includes('|') && Boolean(next.trim())).map(cells)
      result.push(
        <div className="overflow-x-auto" key={result.length}>
          <table className="w-full border-collapse text-left">
            <thead>
              <tr>
                {head.map((cell, position) => (
                  <th className="border-b border-border px-2 py-1 font-semibold" key={position}>
                    {inline(cell)}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {rows.map((row, rowIndex) => (
                <tr key={rowIndex}>
                  {row.map((cell, position) => (
                    <td className="border-b border-border px-2 py-1 align-top" key={position}>
                      {inline(cell)}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>,
      )
    } else {
      index += 1
      const paragraph = [line, ...take((next) => Boolean(next.trim()) && !startsBlock(next))]
      result.push(<p key={result.length}>{inline(paragraph.join('\n'))}</p>)
    }
  }

  return result
}

export function Markdown({ className = '', content }: { className?: string; content: string }) {
  return <div className={`space-y-3 break-words text-sm leading-6 [&_p]:whitespace-pre-line ${className}`}>{blocks(content)}</div>
}
