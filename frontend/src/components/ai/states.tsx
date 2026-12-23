import { LoaderCircle } from 'lucide-react'
import type { ReactNode } from 'react'

import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { errorMessage } from '@/features/ai/api'

export function LoadingState({ label = 'Loading…' }: { label?: string }) {
  return (
    <p className="flex items-center gap-2 text-sm text-muted-foreground" role="status">
      <LoaderCircle className="h-4 w-4 shrink-0 animate-spin" />
      {label}
    </p>
  )
}

export function ErrorState({ error, onRetry, title }: { error: unknown; onRetry?: () => void; title: string }) {
  return (
    <Alert variant="destructive">
      <AlertTitle>{title}</AlertTitle>
      <AlertDescription className="space-y-3">
        <p>{errorMessage(error, 'The request failed.')}</p>
        {onRetry ? (
          <Button onClick={onRetry} size="sm" type="button" variant="outline">
            Try again
          </Button>
        ) : null}
      </AlertDescription>
    </Alert>
  )
}

export function EmptyState({ children }: { children: ReactNode }) {
  return (
    <div className="rounded-xl border border-dashed border-border px-4 py-6 text-sm text-muted-foreground">
      {children}
    </div>
  )
}

export type Notice = { error: boolean; text: string } | null

export function NoticeAlert({ notice }: { notice: Notice }) {
  if (!notice) return null
  return (
    <Alert role="status" variant={notice.error ? 'destructive' : 'success'}>
      <AlertDescription className="break-words">{notice.text}</AlertDescription>
    </Alert>
  )
}
