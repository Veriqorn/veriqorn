import { useState } from 'react'

import { SelectField } from '@/components/settings/ai-form-controls'
import { Card, CardContent } from '@/components/ui/card'
import { normalizeProjectId } from '@/lib/project-paths'
import { useSettings } from '@/providers/settings-provider'

/** Repositories and indexes belong to a project; this follows the active one until another is picked. */
export function useProjectChoice() {
  const { activeProjectId, projects } = useSettings()
  const [picked, setPicked] = useState<null | string>(null)
  const options = projects
    .filter((project) => !project.isArchived)
    .map((project) => ({ label: project.name, value: normalizeProjectId(project.id) }))

  return { options, projectId: picked ?? activeProjectId, setProjectId: setPicked }
}

export function ProjectPicker({ options, projectId, setProjectId }: ReturnType<typeof useProjectChoice>) {
  if (options.length < 2) return null
  return (
    <Card>
      <CardContent className="max-w-sm pt-6">
        <SelectField
          hint="Each project has its own repositories and source index."
          label="Project"
          onChange={setProjectId}
          options={options}
          value={projectId}
        />
      </CardContent>
    </Card>
  )
}
