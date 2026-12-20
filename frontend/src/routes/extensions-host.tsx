import { useQuery } from '@tanstack/react-query'
import { createRoute, useRouterState } from '@tanstack/react-router'
import { useEffect, useState, type ComponentType } from 'react'

import { isFrontendContributionEntitled, loadFrontendExtensions, routeContributions, type LoadedFrontendExtension } from '@/extensions/registry'
import { getAiLicenseConfigQueryOptions, getCapabilitiesQueryOptions } from '@/lib/queries'
import { useRuntime } from '@/providers/runtime-provider'
import { authedRoute } from '@/routes/authed'

export const extensionsHostRoute = createRoute({
  component: ExtensionsHostPage,
  getParentRoute: () => authedRoute,
  path: 'extensions/$',
})

type LoadState =
  | { status: 'loading' }
  | { status: 'error'; message: string }
  | { status: 'ready'; extensions: LoadedFrontendExtension[] }

function ExtensionsHostPage() {
  const pathname = useRouterState({ select: (state) => state.location.pathname })
  const { apiClient } = useRuntime()
  const [state, setState] = useState<LoadState>({ status: 'loading' })
  const capabilitiesQuery = useQuery(getCapabilitiesQueryOptions(apiClient))
  const licenseConfigQuery = useQuery(getAiLicenseConfigQueryOptions(apiClient))

  useEffect(() => {
    let active = true
    loadFrontendExtensions()
      .then((extensions) => { if (active) setState({ status: 'ready', extensions }) })
      .catch((error) => { if (active) setState({ status: 'error', message: error instanceof Error ? error.message : String(error) }) })
    return () => { active = false }
  }, [])

  if (state.status === 'loading') return <div className="p-6 text-sm text-muted-foreground">Loading extension…</div>
  if (state.status === 'error') return <div className="p-6 text-sm text-destructive">Unable to load extension: {state.message}</div>

  // Resolve from the browser pathname rather than TanStack's splat-param name.
  // The param name differs between router versions, while extension paths are
  // absolute and stable (for example, /extensions/ai/chat).
  const path = pathname.replace(/^\/extensions\//, '').replace(/^\/+/, '')
  const route = routeContributions(state.extensions).find(
    (candidate) => candidate.path.replace(/^\/extensions\//, '').replace(/^\/+/, '') === path,
  )
  if (!route) return <div className="p-6 text-sm text-muted-foreground">Extension page not found.</div>

  const hasStoredProConfig =
    licenseConfigQuery.data?.mode === 'pro_self_hosted' &&
    licenseConfigQuery.data?.hasStoredLicense === true
  const isProLicensed = Boolean(capabilitiesQuery.data?.licensed) || hasStoredProConfig
  if (!isFrontendContributionEntitled(route.requiredEntitlement, isProLicensed, capabilitiesQuery.data?.bundledEntitlements)) {
    return (
      <div className="p-6">
        <h1 className="text-lg font-semibold">{capabilitiesQuery.data?.mode === 'open_self_hosted' ? 'Feature unavailable' : 'Enterprise license required'}</h1>
        <p className="mt-2 text-sm text-muted-foreground">
          This extension is installed, but its required entitlement is not active for this installation.
        </p>
      </div>
    )
  }

  const Component = route.component as ComponentType
  return <Component />
}
