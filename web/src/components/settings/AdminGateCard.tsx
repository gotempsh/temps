// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { isForbiddenRead } from '@/lib/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  getAdminGateOptions,
  patchAdminGateMutation,
} from '@/api/client/@tanstack/react-query.gen'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Globe, Loader2, Lock, Save } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import { adminGateIsOpen, suggestedConsoleHost } from './admin-gate'

/** The hostname the admin is using right now, when rendered in a browser. */
function currentHostname(): string {
  return typeof window === 'undefined' ? '' : window.location.hostname
}

/**
 * Admin Gate management card.
 *
 * The admin gate is a defense-in-depth IP/host allowlist enforced *in front
 * of* the admin listener. This card lets a SettingsWrite user manage the
 * lists at runtime — but only when env vars haven't pinned the config.
 * When `TEMPS_ADMIN_ALLOWED_IPS` (or its siblings) is set, the backend
 * returns `editable: false` and the UI renders read-only with a banner
 * explaining why.
 */
export function AdminGateCard() {
  const queryClient = useQueryClient()
  const { data, isLoading, error, refetch } = useQuery(getAdminGateOptions())

  const [allowedIpsText, setAllowedIpsText] = useState('')
  const [allowedHostsText, setAllowedHostsText] = useState('')
  const [trustForwardedFor, setTrustForwardedFor] = useState(false)
  const [dirty, setDirty] = useState(false)
  const [loadedData, setLoadedData] = useState(data)

  if (data !== loadedData) {
    setLoadedData(data)
    setAllowedIpsText((data?.allowed_ips ?? []).join('\n'))
    setAllowedHostsText((data?.allowed_hosts ?? []).join('\n'))
    setTrustForwardedFor(Boolean(data?.trust_forwarded_for))
    setDirty(false)
  }

  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()

  const updateMutation = useMutation({
    ...patchAdminGateMutation(),
    onSuccess: (next) => {
      queryClient.setQueryData(getAdminGateOptions().queryKey, next)
      setDirty(false)
      toast.success('Admin gate updated')
    },
    onError: (err, variables) => {
      if (
        handleSensitiveActionError(err, () => updateMutation.mutate(variables))
      ) {
        return
      }
      const maybeDetail =
        err && typeof err === 'object' && 'detail' in err
          ? (err as { detail?: unknown }).detail
          : undefined
      toast.error(
        typeof maybeDetail === 'string'
          ? maybeDetail
          : 'Failed to update admin gate'
      )
    },
  })

  if (isLoading) {
    return (
      <Card>
        <CardContent className="space-y-4">
          <Skeleton className="h-24 w-full" />
          <Skeleton className="h-24 w-full" />
          <Skeleton className="h-8 w-1/2" />
        </CardContent>
      </Card>
    )
  }

  if (error || !data) {
    return (
      <Card>
        <CardContent>
          <ReadFailure
            resource="Admin access gate"
            error={error}
            onRetry={isForbiddenRead(error) ? undefined : () => void refetch()}
          />
        </CardContent>
      </Card>
    )
  }

  const editable = data.editable === true
  const envOverride = data.source === 'env'
  const open = adminGateIsOpen(data)
  const suggestedHost = suggestedConsoleHost(currentHostname())

  const restrictToHost = (host: string) => {
    updateMutation.mutate({
      body: {
        allowed_ips: data.allowed_ips ?? [],
        allowed_hosts: [host],
        trust_forwarded_for: Boolean(data.trust_forwarded_for),
      },
    })
  }

  const onSubmit = () => {
    const allowed_ips = allowedIpsText
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean)
    const allowed_hosts = allowedHostsText
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean)
    updateMutation.mutate({
      body: {
        allowed_ips,
        allowed_hosts,
        trust_forwarded_for: trustForwardedFor,
      },
    })
  }

  return (
    <Card>
      <CardContent className="space-y-4">
        {envOverride && (
          <Alert>
            <Lock className="h-4 w-4" />
            <AlertTitle>Managed by environment variables</AlertTitle>
            <AlertDescription>
              <code>TEMPS_ADMIN_ALLOWED_IPS</code> /{' '}
              <code>TEMPS_ADMIN_ALLOWED_HOSTS</code> /{' '}
              <code>TEMPS_ADMIN_TRUST_FORWARDED_FOR</code> are set on the
              process — the lists below are read-only. Unset those env vars and
              restart the server to manage the gate from this page.
            </AlertDescription>
          </Alert>
        )}

        {open && editable && (
          <Alert>
            <Globe className="h-4 w-4" />
            <AlertTitle>
              The console answers on any hostname and address
            </AlertTitle>
            <AlertDescription className="space-y-2">
              <p>
                Anyone who reaches this server, including by its IP address,
                gets the login page.{' '}
                {suggestedHost ? (
                  <>
                    Restrict it to <code>{suggestedHost}</code>, the hostname
                    you are using now.
                  </>
                ) : (
                  <>
                    Open the console through its domain name to restrict it to
                    that hostname, or add allowed IPs below.
                  </>
                )}
              </p>
              {suggestedHost && (
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  // The shortcut saves the stored rules plus this hostname;
                  // with unsaved edits below it would silently discard them.
                  disabled={updateMutation.isPending || dirty}
                  onClick={() => restrictToHost(suggestedHost)}
                >
                  {updateMutation.isPending && (
                    <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  )}
                  Only answer on {suggestedHost}
                </Button>
              )}
              {suggestedHost && dirty && (
                <p className="text-xs text-muted-foreground">
                  Save the edits below first; this shortcut would replace them.
                </p>
              )}
            </AlertDescription>
          </Alert>
        )}

        <div className="space-y-2">
          <Label htmlFor="admin-gate-ips">Allowed IPs / CIDRs</Label>
          <Textarea
            id="admin-gate-ips"
            placeholder={'10.0.0.0/8\n203.0.113.5\n2001:db8::/32'}
            rows={4}
            value={allowedIpsText}
            disabled={!editable}
            onChange={(e) => {
              setAllowedIpsText(e.target.value)
              setDirty(true)
            }}
          />
          <p className="text-xs text-muted-foreground">
            One entry per line. Leave empty to allow any source.
          </p>
        </div>

        <div className="space-y-2">
          <Label htmlFor="admin-gate-hosts">Allowed host headers</Label>
          <Textarea
            id="admin-gate-hosts"
            placeholder={'admin.example.com\nconsole.internal'}
            rows={3}
            value={allowedHostsText}
            disabled={!editable}
            onChange={(e) => {
              setAllowedHostsText(e.target.value)
              setDirty(true)
            }}
          />
          <p className="text-xs text-muted-foreground">
            One hostname per line. Port is stripped. Leave empty to accept any
            Host header.
          </p>
        </div>

        <div className="flex items-start justify-between rounded-lg border p-3">
          <div className="space-y-0.5">
            <Label htmlFor="admin-gate-xff" className="text-sm">
              Trust <code className="text-xs">X-Forwarded-For</code> from
              loopback
            </Label>
            <p className="text-xs text-muted-foreground max-w-prose">
              When enabled, the gate uses the leftmost XFF entry as the client
              IP — but only when the immediate peer is loopback (127.0.0.0/8 or
              ::1). Required when the admin listener sits behind a local reverse
              proxy. External clients cannot spoof XFF.
            </p>
          </div>
          <Switch
            id="admin-gate-xff"
            checked={trustForwardedFor}
            disabled={!editable}
            onCheckedChange={(checked) => {
              setTrustForwardedFor(checked)
              setDirty(true)
            }}
          />
        </div>

        {editable && dirty && (
          <div className="flex justify-end pt-2">
            <Button
              type="button"
              onClick={onSubmit}
              disabled={updateMutation.isPending}
              size="sm"
            >
              {updateMutation.isPending ? (
                <>
                  <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  Saving...
                </>
              ) : (
                <>
                  <Save className="mr-2 h-4 w-4" />
                  Save
                </>
              )}
            </Button>
          </div>
        )}
      </CardContent>
      {verificationDialog}
    </Card>
  )
}
