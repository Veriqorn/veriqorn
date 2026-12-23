export interface SidebarNavigationItem {
  icon: 'BookOpen' | 'LayoutDashboard' | 'Rocket' | 'Settings' | 'Shield'
  id: 'coverage' | 'knowledge-base' | 'launches' | 'overview' | 'settings'
  label: string
  to?:
    | '/projects/$projectId/coverage'
    | '/projects/$projectId/dashboard'
    | '/projects/$projectId/launches'
    | '/settings'
}

export const sidebarNavigation: SidebarNavigationItem[] = [
  {
    id: 'overview',
    icon: 'LayoutDashboard',
    label: 'Overview',
    to: '/projects/$projectId/dashboard',
  },
  {
    id: 'launches',
    icon: 'Rocket',
    label: 'Launches',
    to: '/projects/$projectId/launches',
  },
  {
    id: 'coverage',
    icon: 'Shield',
    label: 'Coverage',
    to: '/projects/$projectId/coverage',
  },
  {
    id: 'knowledge-base',
    icon: 'BookOpen',
    label: 'Knowledge Base',
    // No `to`: the knowledge base is a site of its own.
  },
  {
    id: 'settings',
    icon: 'Settings',
    label: 'Settings',
    to: '/settings',
  },
]
