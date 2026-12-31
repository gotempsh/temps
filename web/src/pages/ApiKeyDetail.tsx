// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect, useState } from 'react'
import { useNavigate, useParams } from 'react-router'
import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Badge } from '@/components/ui/badge'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  getApiKeyOptions,
  getApiKeyQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { deleteApiKey, activateApiKey, deactivateApiKey } from '@/api/client'
import { useApiKeyPermissions } from '@/components/api-keys/useApiKeyPermissions'
import {
  AGENT_KEY_ROLE,
  apiKeyCanActivate,
  apiKeyCanDeactivate,
  apiKeyRoleLabel,
  apiKeyStatusDisplay,
  msUntilApiKeyExpiry,
} from '@/components/api-keys/api-key-display'
import { usePageTitle } from '@/hooks/usePageTitle'
import { isVerifiedNotFound } from '@/lib/read-failure'
import {
  invalidateApiKeyQueries,
  keyChangeWasSaved,
} from '@/lib/api-key-queries'
import {
  Button,
  Callout,
  Detail,
  PageState,
  Status,
  fmtDateTime,
  fmtRelativeTime,
  type DetailFact,
} from '@temps-sdk/ds'
import { ArrowLeft, Check, Key, Shield, Trash2, X } from 'lucide-react'
import { toast } from 'sonner'
import { networksSummary } from './api-key-networks'

/** Refetch a moment after the expiry so the server sees it as passed. */
const EXPIRY_REFETCH_SLACK_MS = 1000

// Helper component to display permissions with show more/less functionality
interface PermissionsDisplayProps {
  permissions: string[]
}

function PermissionsDisplay({ permissions }: PermissionsDisplayProps) {
  const [showAll, setShowAll] = useState(false)
  const displayPermissions = showAll ? permissions : permissions.slice(0, 10)
  const hasMore = permissions.length > 10

  return (
    <>
      <div className="mt-2 flex flex-wrap gap-2">
        {displayPermissions.map((permission: string) => (
          <Badge key={permission} variant="secondary">
            {permission}
          </Badge>
        ))}
      </div>
      <div className="mt-2 flex items-center justify-between">
        <p className="text-sm text-muted-foreground">
          Total: {permissions.length} permission
          {permissions.length !== 1 ? 's' : ''}
        </p>
        {hasMore && (
          <Button
            variant="ghost"
            size="sm"
            className="h-auto p-0 text-sm"
            onClick={() => setShowAll(!showAll)}
          >
            {showAll ? 'Show less' : `Show ${permissions.length - 10} more`}
          </Button>
        )}
      </div>
    </>
  )
}

function apiKeyFacts(apiKey: {
  id: number
  role_type: string
  created_at: string
  last_used_at?: string | null
  expires_at?: string | null
  allowed_cidrs?: string[] | null
}): DetailFact[] {
  return [
    { label: 'ID', value: <span className="font-mono">{apiKey.id}</span> },
    {
      label: 'Access level',
      value: apiKeyRoleLabel(apiKey.role_type),
    },
    {
      label: 'Created',
      value: (
        <span title={fmtDateTime(apiKey.created_at)}>
          {fmtRelativeTime(apiKey.created_at)}
        </span>
      ),
    },
    {
      label: 'Last used',
      value: apiKey.last_used_at ? (
        <span title={fmtDateTime(apiKey.last_used_at)}>
          {fmtRelativeTime(apiKey.last_used_at)}
        </span>
      ) : (
        'Never'
      ),
    },
    {
      label: 'Expires',
      value: apiKey.expires_at ? (
        <span title={fmtDateTime(apiKey.expires_at)}>
          {fmtRelativeTime(apiKey.expires_at)}
        </span>
      ) : (
        'Never'
      ),
    },
    {
      label: 'Allowed from',
      value: (
        <span className="[overflow-wrap:anywhere]">
          {networksSummary(apiKey.allowed_cidrs)}
        </span>
      ),
    },
  ]
}

function ApiKeyDetailSkeleton({ backAction }: { backAction: React.ReactNode }) {
  return (
    <Detail
      embedded
      title={<Skeleton className="h-7 w-48" />}
      actions={backAction}
      facts={[0, 1, 2, 3, 4, 5].map(() => ({
        label: <Skeleton className="h-3 w-16" />,
        value: <Skeleton className="h-4 w-24" />,
      }))}
      main={
        <Card>
          <CardHeader>
            <Skeleton className="h-5 w-40" />
            <Skeleton className="mt-2 h-4 w-64" />
          </CardHeader>
          <CardContent className="space-y-4">
            <Skeleton className="h-14 w-full rounded-lg" />
            <Skeleton className="h-14 w-full rounded-lg" />
          </CardContent>
        </Card>
      }
    />
  )
}

export default function ApiKeyDetail() {
  usePageTitle('API key details')
  const navigate = useNavigate()
  const { id } = useParams<{ id: string }>()
  const queryClient = useQueryClient()
  const [confirmingDelete, setConfirmingDelete] = useState(false)

  const apiKeyId = Number(id)
  const validId = Number.isInteger(apiKeyId) && apiKeyId > 0
  // The generated options throw the server's Problem Details on a non-2xx
  // response. A hand-written queryFn returning `response.data` resolved to
  // `undefined` instead, and react-query replaced the server's reason with
  // its own "data is undefined" error.
  const apiKeyKey = getApiKeyQueryKey({ path: { id: apiKeyId } })
  const apiKeyQuery = useQuery({
    ...getApiKeyOptions({ path: { id: apiKeyId } }),
    enabled: validId,
  })
  const {
    data: apiKey,
    isLoading,
    error: apiKeyError,
    refetch: refetchApiKey,
  } = apiKeyQuery

  useEffect(() => {
    if (apiKey && apiKeyError) {
      toast.error('Failed to refresh API key', {
        action: { label: 'Retry', onClick: () => void refetchApiKey() },
      })
    }
  }, [apiKey, apiKeyError, refetchApiKey])

  // The server computed `status` when it answered. Ask again once the key's
  // expiry passes so the verdict does not keep saying Active on an open page.
  useEffect(() => {
    if (!apiKey) return
    const remaining = msUntilApiKeyExpiry(apiKey, Date.now())
    if (remaining == null) return
    const timer = setTimeout(
      () => void refetchApiKey(),
      remaining + EXPIRY_REFETCH_SLACK_MS
    )
    return () => clearTimeout(timer)
  }, [apiKey, refetchApiKey])

  const { data: permissionsData } = useApiKeyPermissions()

  const deleteMutation = useMutation({
    mutationFn: () =>
      deleteApiKey({ path: { id: parseInt(id!) }, throwOnError: true }),
    meta: {
      errorTitle: 'Failed to delete API key',
    },
    onSuccess: () => {
      invalidateApiKeyQueries(queryClient)
      toast.success('API key deleted successfully')
      navigate('/settings/keys')
    },
    // A deletion saved before the agent proxy confirmed the cut is gone all
    // the same: leave its page.
    onSettled: (_data, error) => {
      if (!error) return
      void invalidateApiKeyQueries(queryClient)
      if (keyChangeWasSaved(error)) navigate('/settings/keys')
    },
  })

  const activateMutation = useMutation({
    mutationFn: () =>
      activateApiKey({ path: { id: parseInt(id!) }, throwOnError: true }),
    meta: {
      errorTitle: 'Failed to activate API key',
    },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: apiKeyKey })
      invalidateApiKeyQueries(queryClient)
      toast.success('API key activated')
    },
  })

  const deactivateMutation = useMutation({
    mutationFn: () =>
      deactivateApiKey({ path: { id: parseInt(id!) }, throwOnError: true }),
    meta: {
      errorTitle: 'Failed to deactivate API key',
    },
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: apiKeyKey })
      invalidateApiKeyQueries(queryClient)
      toast.success('API key deactivated')
    },
    onSettled: (_data, error) => {
      if (!error) return
      void queryClient.invalidateQueries({ queryKey: apiKeyKey })
      void invalidateApiKeyQueries(queryClient)
    },
  })

  const backAction = (
    <Button
      variant="ghost"
      size="sm"
      onClick={() => navigate('/settings/keys')}
    >
      <ArrowLeft className="mr-2 h-4 w-4" />
      Back to API keys
    </Button>
  )

  if (isLoading) {
    return <ApiKeyDetailSkeleton backAction={backAction} />
  }

  if (!apiKey && apiKeyError && !isVerifiedNotFound(apiKeyError)) {
    return (
      <div className="space-y-4">
        <ReadFailure
          resource="API key"
          error={apiKeyError}
          onRetry={() => void refetchApiKey()}
          retrying={apiKeyQuery.isFetching}
        />
        {backAction}
      </div>
    )
  }

  if (!apiKey) {
    return (
      <PageState
        variant="empty"
        icon={Key}
        title="API key not found"
        description="This API key does not exist or has been deleted."
        action={backAction}
      />
    )
  }

  const verdict = apiKeyStatusDisplay(apiKey)

  return (
    <Detail
      embedded
      title={apiKey.name}
      description="API key details and permissions"
      verdict={<Status tone={verdict.tone} label={verdict.label} />}
      actions={
        <>
          {backAction}
          {apiKeyCanDeactivate(apiKey) ? (
            <Button
              variant="outline"
              size="sm"
              onClick={() => deactivateMutation.mutate()}
              busy={deactivateMutation.isPending}
              busyLabel="Deactivating…"
            >
              <X className="mr-2 h-4 w-4" />
              Deactivate
            </Button>
          ) : !apiKeyCanActivate(apiKey) ? null : (
            <Button
              variant="outline"
              size="sm"
              onClick={() => activateMutation.mutate()}
              busy={activateMutation.isPending}
              busyLabel="Activating…"
            >
              <Check className="mr-2 h-4 w-4" />
              Activate
            </Button>
          )}
          <Button
            variant="destructive"
            size="sm"
            onClick={() => setConfirmingDelete(true)}
          >
            <Trash2 className="mr-2 h-4 w-4" />
            Delete
          </Button>
          <ConfirmDeleteDialog
            open={confirmingDelete}
            onOpenChange={setConfirmingDelete}
            resourceType="API key"
            resourceName={apiKey.name}
            consequences={`Key ${apiKey.key_prefix}... stops working immediately; any application using it loses access.`}
            isPending={deleteMutation.isPending}
            onConfirm={() => deleteMutation.mutate()}
          />
        </>
      }
      facts={apiKeyFacts(apiKey)}
      main={
        <>
          {apiKeyError && (
            <ReadFailure
              resource="API key"
              error={apiKeyError}
              cached
              onRetry={() => apiKeyQuery.refetch()}
              retrying={apiKeyQuery.isFetching}
            />
          )}
          {apiKey.role_type === AGENT_KEY_ROLE ? (
            !apiKey.is_active ? (
              <Callout tone="warning" title="This agent key is revoked">
                It cannot be reactivated. Issue a new one from its vault.
              </Callout>
            ) : (
              <Callout title="Agent key">
                Revoke it from its vault&apos;s Agent keys tab; revoking ends
                its sessions for good.
              </Callout>
            )
          ) : (
            !apiKey.is_active && (
              <Callout tone="warning" title="This API key is inactive">
                It cannot be used for authentication until reactivated.
              </Callout>
            )
          )}

          <Card>
            <CardHeader>
              <CardTitle className="flex items-center gap-2">
                <Shield className="h-5 w-5" />
                Permissions & access
              </CardTitle>
              <CardDescription>
                Current permissions and access level
              </CardDescription>
            </CardHeader>
            <CardContent className="space-y-6">
              <div>
                <Label className="text-muted-foreground">Permissions</Label>
                <p className="mb-2 mt-1 text-xs text-muted-foreground">
                  Permissions cannot be changed after creation. To change
                  permissions, delete this key and create a new one.
                </p>
                <PermissionsDisplay
                  permissions={
                    apiKey.role_type === 'custom' && apiKey.permissions
                      ? apiKey.permissions
                      : permissionsData?.roles.find(
                          (r) => r.name === apiKey.role_type
                        )?.permissions || []
                  }
                />
              </div>
            </CardContent>
          </Card>
        </>
      }
    />
  )
}
