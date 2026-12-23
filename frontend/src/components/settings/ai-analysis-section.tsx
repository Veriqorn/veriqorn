import { ConnectorsCard } from '@/components/settings/ai-connectors-card'
import { IndexingCard } from '@/components/settings/ai-indexing-card'
import { LlmConnectionCard } from '@/components/settings/ai-llm-card'
import { ProjectPicker, useProjectChoice } from '@/components/settings/ai-project-picker'
import { RepositoriesCard } from '@/components/settings/ai-repositories-card'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'

export function AdminRequired({ what }: { what: string }) {
  return (
    <Alert>
      <AlertTitle>Administrator access required</AlertTitle>
      <AlertDescription>Only platform administrators can configure {what}.</AlertDescription>
    </Alert>
  )
}

export function AiAnalysisSection({ isAdmin }: { isAdmin: boolean }) {
  if (!isAdmin) return <AdminRequired what="AI analysis" />
  return <AiAnalysisSettings />
}

function AiAnalysisSettings() {
  const choice = useProjectChoice()
  return (
    <div className="space-y-6" data-testid="ai-analysis-settings">
      <LlmConnectionCard />
      <ProjectPicker {...choice} />
      <RepositoriesCard key={choice.projectId} projectId={choice.projectId} />
      <IndexingCard key={`index:${choice.projectId}`} projectId={choice.projectId} />
      <ConnectorsCard />
    </div>
  )
}
