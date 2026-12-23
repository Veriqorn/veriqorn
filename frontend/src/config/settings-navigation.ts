import { Bot, Database, Bell, FolderKanban, KeyRound, RefreshCw, Settings, Users, Upload } from 'lucide-react'

export const settingsSections = [
  { id: 'general', label: 'General', icon: Settings },
  { id: 'storage', label: 'Storage', icon: Database },
  { id: 'users', label: 'User Management', icon: Users },
  { id: 'projects', label: 'Projects', icon: FolderKanban },
  { id: 'notifications', label: 'Notifications', icon: Bell },
  { id: 'rerun', label: 'Test Rerun', icon: RefreshCw },
  { id: 'ai-analysis', label: 'AI Analysis', icon: Bot },
  { id: 'auto-indexing', label: 'Auto-Indexing', icon: RefreshCw },
  { id: 'api-keys', label: 'API Keys', icon: KeyRound },
  { id: 'updates', label: 'Platform Updates', icon: Upload },
] as const

/** Sections that only platform administrators can use. */
export const adminSettingsSections: ReadonlySet<string> = new Set(['storage', 'ai-analysis', 'auto-indexing'])

export type SettingsSectionId = (typeof settingsSections)[number]['id']

export const defaultSettingsSection: SettingsSectionId = 'general'

export function isSettingsSectionId(value: string): value is SettingsSectionId {
  return settingsSections.some((section) => section.id === value)
}
