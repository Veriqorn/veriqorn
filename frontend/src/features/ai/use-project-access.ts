import { useQuery } from '@tanstack/react-query'

import { useAuth } from '@/providers/auth-provider'
import { useRuntime } from '@/providers/runtime-provider'

import { asRecords, getData } from './api'

/**
 * What the signed-in user may do in a project: platform administrators
 * everything, others by their membership. Every member may read the member list.
 */
export function useProjectAccess(projectId: string) {
  const { apiClient } = useRuntime()
  const { user } = useAuth()
  const isAdmin = user?.role === 'admin'
  const query = useQuery({
    enabled: !isAdmin && Boolean(user && projectId),
    queryFn: async () => {
      const members = asRecords(
        await getData(apiClient, `/api/v1/projects/${encodeURIComponent(projectId)}/members`),
      )
      const own = members.find((member) => String(member.userId) === String(user?.id))
      return typeof own?.projectRole === 'string' ? own.projectRole : null
    },
    queryKey: ['ai', 'project-role', projectId, user?.id],
  })

  return {
    canMaintain: isAdmin || query.data === 'maintainer' || query.data === 'owner',
    isAdmin,
    isLoading: !isAdmin && query.isLoading,
  }
}
