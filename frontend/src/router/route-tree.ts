import { authedRoute } from '@/routes/authed'
import { codeChatRoute } from '@/routes/code-chat'
import { extensionsHostRoute } from '@/routes/extensions-host'
import { globalDashboardRoute, globalLaunchDetailRoute, globalLaunchesRoute } from '@/routes/global-redirects'
import { homeRoute } from '@/routes/home'
import { loginRoute } from '@/routes/login'
import { profileRoute } from '@/routes/profile'
import { projectCoverageRoute } from '@/routes/project-coverage'
import { projectDashboardRoute } from '@/routes/project-dashboard'
import { projectKnowledgeBaseRoute } from '@/routes/project-knowledge-base'
import { projectLaunchDetailRoute } from '@/routes/project-launch-detail'
import { projectLaunchesRoute } from '@/routes/project-launches'
import { projectLayoutRoute } from '@/routes/project-layout'
import { projectTestResultsRoute } from '@/routes/project-test-results'
import { rootRoute } from '@/routes/root'
import { settingsRoute } from '@/routes/settings'

const projectRouteTree = projectLayoutRoute.addChildren([
  projectDashboardRoute,
  projectLaunchesRoute,
  projectLaunchDetailRoute,
  projectTestResultsRoute,
  projectCoverageRoute,
  projectKnowledgeBaseRoute,
])

const authedRouteTree = authedRoute.addChildren([
  globalDashboardRoute,
  globalLaunchesRoute,
  globalLaunchDetailRoute,
  extensionsHostRoute,
  codeChatRoute,
  profileRoute,
  settingsRoute,
  projectRouteTree,
])

export const routeTree = rootRoute.addChildren([homeRoute, loginRoute, authedRouteTree])
