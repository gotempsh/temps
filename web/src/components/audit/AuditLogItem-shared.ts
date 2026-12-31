// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { AuditLogIpInfo, AuditLogUserInfo } from '@/api/client'
import { isContainerAccess } from '@/lib/container-access-audit'
import { vaultAuditLabel } from '@/lib/vault-audit'
import { TERMS } from '@/lib/terminology'
import {
  Bell,
  Box,
  Boxes,
  ChartLine,
  Database,
  FileCode,
  FolderKanban,
  GitBranch,
  Globe,
  HardDrive,
  KeyRound,
  LogIn,
  Mail,
  Plug,
  Rocket,
  Server,
  Settings,
  Shield,
  Terminal,
  UserCog,
  Wand2,
  Webhook,
  Workflow,
} from 'lucide-react'

export interface AuditLogItemProps {
  id: number
  operation_type: string
  /** ISO 8601, UTC. */
  audit_date: string
  user?: AuditLogUserInfo
  ip_address?: AuditLogIpInfo
  data?: Record<string, unknown>
}

export type Category =
  | 'vault'
  | 'plugin'
  | 'auth'
  | 'user'
  | 'mfa'
  | 'group'
  | 'project'
  | 'deployment'
  | 'container'
  | 'workspace'
  | 'service'
  | 'backup'
  | 'pipeline'
  | 'skill'
  | 'mcp'
  | 'secret'
  | 'agent'
  | 'domain'
  | 'email'
  | 'webhook'
  | 'notification'
  | 'storage'
  | 'analytics'
  | 'platform'
  | 'other'

// Titlecase an UNKNOWN_OP_TYPE into "Unknown Op Type"
export function humanize(op: string): string {
  return op
    .toLowerCase()
    .split('_')
    .filter(Boolean)
    .map((w) => w.charAt(0).toUpperCase() + w.slice(1))
    .join(' ')
}

export function categorize(op: string): Category {
  if (vaultAuditLabel(op)) return 'vault'
  if (op.startsWith('EXTERNAL_PLUGIN_')) return 'plugin'
  if (
    op.startsWith('LOGIN_') ||
    op.startsWith('AUTH_') ||
    op.startsWith('OIDC_') ||
    op === 'USER_LOGOUT' ||
    op === 'PASSWORD_RESET' ||
    op === 'EMAIL_VERIFIED' ||
    op === 'PERMISSION_DENIED'
  )
    return 'auth'
  if (op === 'ADMIN_MFA_RESET') return 'mfa'
  if (op === 'ADMIN_PASSWORD_RESET') return 'user'
  if (op.startsWith('USER_') || op.startsWith('ROLE_')) return 'user'
  if (op.startsWith('MFA_') || op.startsWith('SECOND_FACTOR_')) return 'mfa'
  if (
    op.startsWith('DEPLOYMENT_') ||
    op.startsWith('DEPLOY_FROM_') ||
    op.startsWith('STATIC_BUNDLE_') ||
    op.startsWith('EXTERNAL_IMAGE_')
  )
    return 'deployment'
  if (op === 'CONTAINER_ACTION' || isContainerAccess(op)) return 'container'
  if (op.startsWith('WORKSPACE_')) return 'workspace'
  // Project groups are the console's "Projects"; checked before the broader
  // PROJECT_ prefix, which covers single services.
  if (
    op.startsWith('PROJECT_GROUP_') ||
    op.startsWith('TEMPLATE_INSTANTIATION_')
  )
    return 'group'
  if (
    op.startsWith('PROJECT_') ||
    op.startsWith('ENVIRONMENT_') ||
    op === 'DEPLOYMENT_CONFIG_UPDATED'
  )
    return 'project'
  if (op.startsWith('EXTERNAL_SERVICE_')) return 'service'
  if (
    op.startsWith('S3_SOURCE_') ||
    op.startsWith('BACKUP_') ||
    op === 'BACKUP_RUN' ||
    op === 'CONTROL_PLANE_RESTORE_RUN'
  )
    return 'backup'
  if (op.startsWith('PIPELINE_')) return 'pipeline'
  if (op.startsWith('SKILL_')) return 'skill'
  if (op.startsWith('MCP_')) return 'mcp'
  if (op.startsWith('SECRET_')) return 'secret'
  if (op.startsWith('AGENT_') || op.startsWith('AUTOFIXER_')) return 'agent'
  if (op.startsWith('DOMAIN_') || op === 'DNS_CHALLENGE_SETUP') return 'domain'
  if (op.startsWith('EMAIL_')) return 'email'
  if (op.startsWith('WEBHOOK_')) return 'webhook'
  if (op.startsWith('NOTIFICATION_') || op === 'WEEKLY_DIGEST_TRIGGERED')
    return 'notification'
  if (op.startsWith('BLOB_SERVICE_') || op.startsWith('KV_SERVICE_'))
    return 'storage'
  if (op.startsWith('VISITOR_') || op.startsWith('ANALYTICS_'))
    return 'analytics'
  if (
    op === 'SETTINGS_UPDATED' ||
    op === 'JOIN_TOKEN_GENERATED' ||
    op === 'JOIN_TOKEN_REVOKED' ||
    op === 'LOGS_PURGED' ||
    op === 'AUDIT_LOG_EXPORTED' ||
    op === 'API_KEY_CREATED' ||
    op === 'DNS_PROVIDER_CREATED' ||
    op === 'GIT_PROVIDER_CREATED' ||
    op.startsWith('GIT_CONNECTION_') ||
    op === 'CLUSTER_COMPUTE_POOL_CHANGED' ||
    op === 'WIREGUARD_MESH_ENABLED' ||
    op === 'CONTROL_PLANE_NETWORK_CONFIGURED' ||
    op === 'STATELESS_CONTROL_PLANE_BOUND'
  )
    return 'platform'
  return 'other'
}

export const CATEGORY_META: Record<
  Category,
  { label: string; icon: typeof LogIn; tone: string }
> = {
  plugin: {
    label: 'Plugin',
    icon: Plug,
    tone: 'bg-muted text-muted-foreground',
  },
  auth: {
    label: 'Auth',
    icon: LogIn,
    tone: 'bg-blue-500/10 text-blue-700 dark:text-blue-400',
  },
  user: {
    label: 'User',
    icon: UserCog,
    tone: 'bg-purple-500/10 text-purple-700 dark:text-purple-400',
  },
  mfa: {
    label: 'MFA',
    icon: Shield,
    tone: 'bg-emerald-500/10 text-emerald-700 dark:text-emerald-400',
  },
  group: {
    label: TERMS.group.singular,
    icon: Boxes,
    tone: 'bg-violet-500/10 text-violet-700 dark:text-violet-400',
  },
  project: {
    label: TERMS.service.singular,
    icon: FolderKanban,
    tone: 'bg-indigo-500/10 text-indigo-700 dark:text-indigo-400',
  },
  service: {
    label: 'External service',
    icon: Plug,
    tone: 'bg-cyan-500/10 text-cyan-700 dark:text-cyan-400',
  },
  backup: {
    label: 'Backup',
    icon: HardDrive,
    tone: 'bg-amber-500/10 text-amber-700 dark:text-amber-400',
  },
  pipeline: {
    label: 'Pipeline',
    icon: GitBranch,
    tone: 'bg-sky-500/10 text-sky-700 dark:text-sky-400',
  },
  skill: {
    label: 'Skill',
    icon: Wand2,
    tone: 'bg-fuchsia-500/10 text-fuchsia-700 dark:text-fuchsia-400',
  },
  mcp: {
    label: 'MCP',
    icon: Workflow,
    tone: 'bg-teal-500/10 text-teal-700 dark:text-teal-400',
  },
  vault: {
    label: 'Vault',
    icon: KeyRound,
    tone: 'bg-muted text-muted-foreground',
  },
  secret: {
    label: 'Secret',
    icon: KeyRound,
    tone: 'bg-rose-500/10 text-rose-700 dark:text-rose-400',
  },
  deployment: {
    label: 'Deploy',
    icon: Rocket,
    tone: 'bg-violet-500/10 text-violet-700 dark:text-violet-400',
  },
  container: {
    label: 'Container',
    icon: Server,
    tone: 'bg-slate-500/10 text-slate-700 dark:text-slate-400',
  },
  workspace: {
    label: 'Workspace',
    icon: Terminal,
    tone: 'bg-zinc-500/10 text-zinc-700 dark:text-zinc-300',
  },
  agent: {
    label: 'Agent',
    icon: Wand2,
    tone: 'bg-pink-500/10 text-pink-700 dark:text-pink-400',
  },
  domain: {
    label: 'Domain',
    icon: Globe,
    tone: 'bg-lime-500/10 text-lime-700 dark:text-lime-400',
  },
  email: {
    label: 'Email',
    icon: Mail,
    tone: 'bg-orange-500/10 text-orange-700 dark:text-orange-400',
  },
  webhook: {
    label: 'Webhook',
    icon: Webhook,
    tone: 'bg-yellow-500/10 text-yellow-700 dark:text-yellow-400',
  },
  notification: {
    label: 'Notification',
    icon: Bell,
    tone: 'bg-red-500/10 text-red-700 dark:text-red-400',
  },
  storage: {
    label: 'Storage',
    icon: Database,
    tone: 'bg-green-500/10 text-green-700 dark:text-green-400',
  },
  analytics: {
    label: 'Analytics',
    icon: ChartLine,
    tone: 'bg-gray-500/10 text-gray-700 dark:text-gray-400',
  },
  platform: {
    label: 'Platform',
    icon: Settings,
    tone: 'bg-stone-500/10 text-stone-700 dark:text-stone-400',
  },
  other: {
    label: 'Other',
    icon: Box,
    tone: 'bg-muted text-muted-foreground',
  },
}

// For the icon-only placeholder used by the Skill icon import above
// (kept to satisfy the type of Icon entries in CATEGORY_META)
export const _FileCodeIcon = FileCode
