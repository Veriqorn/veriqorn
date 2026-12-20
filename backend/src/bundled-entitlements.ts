import type { EntitlementId } from './entitlements'

export type BundledCapabilityGrants = Readonly<Record<string, readonly EntitlementId[]>>

// Only a build that ships the selected extensions supplies this file.
export const bundledCapabilityGrants: BundledCapabilityGrants | undefined = undefined
