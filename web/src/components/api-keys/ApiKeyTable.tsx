// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@/components/ui/button'
import { Badge } from '@/components/ui/badge'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import {
  MoreHorizontal,
  Key,
  Shield,
  ChevronDown,
  ChevronUp,
  TriangleAlert,
} from 'lucide-react'
import { format } from 'date-fns'
import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { getApiKeyPermissionsOptions } from '@/api/client/@tanstack/react-query.gen'
import type { ApiKeyResponse } from '@/api/client'
import {
  DataTable,
  Status,
  type DataTableColumn,
  type ResponsivePaginationProps,
} from '@temps-sdk/ds'
import { EmptyState } from '@/components/ui/empty-state'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  API_KEY_EXPIRY_TONE_CLASS,
  apiKeyCanActivate,
  apiKeyCanDeactivate,
  apiKeyExpiryTone,
  apiKeyNotes,
  apiKeyRoleLabel,
  apiKeyStatusDisplay,
  permissionCountLabel,
} from './api-key-display'

interface ApiKeyTableProps {
  apiKeys: ApiKeyResponse[] | undefined
  /** Every key the user owns, across pages; decides the empty state. */
  total?: number
  /** Days ahead the server counts as expiring soon, for the tooltip. */
  expiringSoonDays?: number
  /** Days without use after which the server marks a key unused. */
  unusedWarningDays?: number | null
  pagination?: ResponsivePaginationProps
  isLoading: boolean
  /** The list read's error. A failed read is never an empty list. */
  error?: unknown
  onRetry: () => void
  retrying: boolean
  onView: (key: ApiKeyResponse) => void
  onEdit: (key: ApiKeyResponse) => void
  onDelete: (key: ApiKeyResponse) => void
  onActivate: (id: number) => void
  onDeactivate: (id: number) => void
  onCreateClick: () => void
}

// Component for showing permissions with expandable list
function PermissionsDisplay({ apiKey }: { apiKey: ApiKeyResponse }) {
  const [expanded, setExpanded] = useState(false)

  const { data: permissionsData } = useQuery({
    ...getApiKeyPermissionsOptions({}),
  })

  // Get role-based permissions if not custom
  const rolePermissions =
    apiKey.role_type !== 'custom'
      ? permissionsData?.roles.find((r) => r.name === apiKey.role_type)
          ?.permissions || []
      : []

  // Use custom permissions or role permissions
  const allPermissions =
    apiKey.role_type === 'custom' && apiKey.permissions
      ? apiKey.permissions
      : rolePermissions

  const roleLabel = apiKeyRoleLabel(apiKey.role_type)

  if (!allPermissions || allPermissions.length === 0) {
    return <Badge variant="outline">{roleLabel}</Badge>
  }

  const displayPermissions = expanded
    ? allPermissions
    : allPermissions.slice(0, 10)
  const hasMore = allPermissions.length > 10

  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <button
          type="button"
          className="flex cursor-help flex-wrap items-center gap-x-1.5 gap-y-0.5 rounded-sm text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          <Shield className="h-3 w-3 shrink-0" aria-hidden />
          <Badge variant="outline">{roleLabel}</Badge>
          <span className="whitespace-nowrap text-xs text-muted-foreground">
            {permissionCountLabel(allPermissions.length)}
          </span>
        </button>
      </TooltipTrigger>
      <TooltipContent className="max-w-md" side="left">
        <div className="space-y-2">
          <div className="flex items-center justify-between">
            <p className="font-semibold text-xs">
              {apiKey.role_type === 'custom'
                ? 'Custom permissions'
                : `${roleLabel} role permissions`}
            </p>
            {hasMore && (
              <Button
                variant="ghost"
                size="sm"
                className="h-4 px-1"
                aria-label={
                  expanded ? 'Show fewer permissions' : 'Show all permissions'
                }
                aria-expanded={expanded}
                onClick={() => setExpanded(!expanded)}
              >
                {expanded ? (
                  <ChevronUp className="h-3 w-3" />
                ) : (
                  <ChevronDown className="h-3 w-3" />
                )}
              </Button>
            )}
          </div>
          <div className="text-xs space-y-0.5 max-h-60 overflow-y-auto">
            {displayPermissions.map((p) => (
              <div key={p}>• {p}</div>
            ))}
            {!expanded && hasMore && (
              <Button
                variant="ghost"
                size="sm"
                className="text-muted-foreground text-xs h-auto p-0 mt-1"
                onClick={() => setExpanded(true)}
              >
                ...and {allPermissions.length - 10} more
              </Button>
            )}
          </div>
        </div>
      </TooltipContent>
    </Tooltip>
  )
}

function scopeLabel(key: ApiKeyResponse) {
  return key.project_id
    ? `Project #${key.project_id} · ${key.environment_id ? `Environment #${key.environment_id}` : 'All environments'}`
    : 'Account-wide'
}

function ExpiresCell({
  apiKey,
  expiringSoonDays,
}: {
  apiKey: ApiKeyResponse
  expiringSoonDays?: number
}) {
  if (!apiKey.expires_at) return <>Never</>
  const tone = apiKeyExpiryTone(apiKey)
  const date = format(new Date(apiKey.expires_at), 'MMM d, yyyy')
  const title =
    tone === 'expired'
      ? 'Expired'
      : tone === 'expiring-soon'
        ? `Expires within ${expiringSoonDays ?? 30} days`
        : undefined
  return (
    <span
      className={`inline-flex items-center gap-1 whitespace-nowrap ${API_KEY_EXPIRY_TONE_CLASS[tone]}`}
      title={title}
      data-expiry-tone={tone}
    >
      {tone === 'expiring-soon' && (
        <TriangleAlert className="h-3.5 w-3.5 shrink-0" aria-hidden />
      )}
      {date}
      {title && <span className="sr-only"> ({title})</span>}
    </span>
  )
}

function StatusCell({
  apiKey,
  unusedWarningDays,
}: {
  apiKey: ApiKeyResponse
  unusedWarningDays?: number | null
}) {
  const { tone, label } = apiKeyStatusDisplay(apiKey)
  const notes = apiKeyNotes(apiKey, unusedWarningDays)
  return (
    <div className="space-y-1">
      <Status tone={tone} label={label} />
      {notes.map((note) => (
        <p key={note} className="text-xs text-warning-strong">
          {note}
        </p>
      ))}
    </div>
  )
}

export function ApiKeyTable({
  apiKeys,
  total,
  expiringSoonDays,
  unusedWarningDays,
  pagination,
  isLoading,
  error,
  onRetry,
  retrying,
  onView,
  onEdit,
  onDelete,
  onActivate,
  onDeactivate,
  onCreateClick,
}: ApiKeyTableProps) {
  const hasKeys = !!apiKeys && apiKeys.length > 0
  // A page past the end (after deleting the last key on it) has no rows but
  // the user still owns keys: that is not the "no keys yet" state.
  const ownsKeys = hasKeys || (total ?? 0) > 0
  const readFailed = error != null

  // Check the read before the empty branch: a refused or failed read must not
  // tell the user they have no keys and invite them to create the first one.
  if (readFailed && !ownsKeys) {
    return (
      <ReadFailure
        resource="API keys"
        error={error}
        onRetry={onRetry}
        retrying={retrying}
      />
    )
  }

  if (!isLoading && !ownsKeys) {
    return (
      <EmptyState
        size="compact"
        icon={Key}
        title="No API keys yet"
        description="Create a key to call the Temps API from scripts, CI or the CLI."
        action={<Button onClick={onCreateClick}>Create API key</Button>}
      />
    )
  }

  const columns: DataTableColumn<ApiKeyResponse>[] = [
    {
      key: 'name',
      header: 'Name',
      className: 'whitespace-normal [overflow-wrap:anywhere]',
      render: (key) => (
        <button
          onClick={() => onView(key)}
          className="hover:underline cursor-pointer text-left font-medium"
        >
          {key.name}
          <span className="block @3xl:hidden text-xs font-normal text-muted-foreground">
            {scopeLabel(key)}
          </span>
        </button>
      ),
    },
    {
      key: 'key_prefix',
      header: 'Key prefix',
      className: 'hidden @5xl:table-cell',
      render: (key) => (
        <code className="whitespace-nowrap rounded bg-muted px-1 py-0.5 text-xs">
          {key.key_prefix}…
        </code>
      ),
    },
    {
      key: 'permissions',
      header: 'Access level',
      className: 'hidden @xl:table-cell',
      render: (key) => <PermissionsDisplay apiKey={key} />,
    },
    {
      key: 'project_id',
      header: 'Scope',
      className: 'hidden @3xl:table-cell',
      render: (key) =>
        key.project_id ? (
          <span className="text-xs">
            Project #{key.project_id}
            {key.environment_id
              ? ` · Environment #${key.environment_id}`
              : ' · All environments'}
          </span>
        ) : (
          'Account-wide'
        ),
    },
    {
      key: 'status',
      header: 'Status',
      render: (key) => (
        <StatusCell apiKey={key} unusedWarningDays={unusedWarningDays} />
      ),
    },
    {
      key: 'created_at',
      header: 'Created',
      className: 'hidden @7xl:table-cell',
      render: (key) => format(new Date(key.created_at), 'MMM d, yyyy'),
    },
    {
      key: 'last_used_at',
      header: 'Last used',
      className: 'hidden @7xl:table-cell',
      render: (key) =>
        key.last_used_at
          ? format(new Date(key.last_used_at), 'MMM d, yyyy HH:mm')
          : 'Never',
    },
    {
      key: 'expires_at',
      header: 'Expires',
      className: 'hidden @5xl:table-cell',
      render: (key) => (
        <ExpiresCell apiKey={key} expiringSoonDays={expiringSoonDays} />
      ),
    },
    {
      key: 'actions',
      header: 'Actions',
      className: 'text-right',
      render: (key) => (
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button aria-label="Open menu" variant="ghost" size="sm">
              <MoreHorizontal className="h-4 w-4" />
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            <DropdownMenuItem onClick={() => onView(key)}>
              View details
            </DropdownMenuItem>
            <DropdownMenuItem onClick={() => onEdit(key)}>
              Edit
            </DropdownMenuItem>
            {apiKeyCanDeactivate(key) && (
              <DropdownMenuItem onClick={() => onDeactivate(key.id)}>
                Deactivate
              </DropdownMenuItem>
            )}
            {apiKeyCanActivate(key) && (
              <DropdownMenuItem onClick={() => onActivate(key.id)}>
                Activate
              </DropdownMenuItem>
            )}
            <DropdownMenuItem
              className="text-destructive"
              onClick={() => onDelete(key)}
            >
              Delete
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      ),
    },
  ]

  return (
    <TooltipProvider>
      {readFailed && (
        <div className="mb-4">
          <ReadFailure
            resource="API keys"
            error={error}
            cached
            onRetry={onRetry}
            retrying={retrying}
          />
        </div>
      )}
      <DataTable<ApiKeyResponse>
        columns={columns}
        rows={apiKeys ?? []}
        rowKey={(key) => key.id}
        isLoading={isLoading}
        pagination={pagination}
      />
    </TooltipProvider>
  )
}
