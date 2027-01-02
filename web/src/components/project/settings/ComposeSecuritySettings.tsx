// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  updateComposeSecurity,
  type ComposeSecurityCheckDefinition,
  type UpdateComposeSecurityData,
} from '@/api/client'
import { getComposeSecurityOptions } from '@/api/client/@tanstack/react-query.gen'
import {
  AlertDialog,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogCancel,
} from '@/components/ui/alert-dialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ChevronDown, ShieldAlert } from 'lucide-react'
import { useEffect, useState } from 'react'
import { toast } from 'sonner'
import {
  filterComposeSecurityChecks,
  type SecurityCheckStatusFilter,
} from '@/lib/compose-security-filter'
import { scrollToElementId } from '@/lib/scroll-to-element'
import { isApprovalRequired } from '@/lib/approvals'
import {
  composeCheckHostState,
  effectiveDisabledChecks,
  nextDisabledChecks,
} from '@/lib/compose-security-host-policy'

export function ComposeSecuritySettings({
  projectId,
  focusCheck,
}: {
  projectId: number
  focusCheck?: string | null
}) {
  const [legacyAcknowledged, setLegacyAcknowledged] = useState(false)
  const [open, setOpen] = useState(false)
  const [search, setSearch] = useState('')
  const [statusFilter, setStatusFilter] =
    useState<SecurityCheckStatusFilter>('all')
  // A deep link to a check opens the panel filtered to it. Adjusted during
  // render when `focusCheck` changes, so the panel is already open by the time
  // the effect below scrolls to it.
  const [appliedFocusCheck, setAppliedFocusCheck] = useState<
    string | null | undefined
  >(undefined)
  if (focusCheck !== appliedFocusCheck) {
    setAppliedFocusCheck(focusCheck)
    if (focusCheck) {
      setOpen(true)
      setSearch(focusCheck)
      setStatusFilter('all')
    }
  }
  useEffect(() => {
    if (!focusCheck) return
    scrollToElementId('compose-security', { behavior: 'smooth' })
  }, [focusCheck])
  const [pending, setPending] = useState<ComposeSecurityCheckDefinition | null>(
    null
  )
  const [acknowledged, setAcknowledged] = useState(false)
  const queryClient = useQueryClient()
  const options = getComposeSecurityOptions({ path: { id: projectId } })
  const query = useQuery(options)
  const mutation = useMutation({
    retry: false,
    mutationFn: async (request: {
      path: UpdateComposeSecurityData['path']
      body: UpdateComposeSecurityData['body']
    }) => {
      // Problem Details responses omit their status field; preserve the HTTP status.
      const result = await updateComposeSecurity({
        ...request,
        throwOnError: false,
        responseStyle: 'fields',
      })
      // The app-wide handler announces a change held for a second person by
      // the problem's own code and request id.
      if (isApprovalRequired(result.error)) throw result.error
      if (!result.data) {
        throw Object.assign(
          new Error('Could not save Compose security settings'),
          {
            status: result.response?.status,
            detail: (result.error as { detail?: string } | undefined)?.detail,
          }
        )
      }
      return result.data
    },
    onSuccess: (data) => {
      queryClient.setQueryData(options.queryKey, data)
      setPending(null)
      setAcknowledged(false)
      toast.success(
        'Compose security settings saved. Applies on the next deployment.'
      )
    },
    onError: (error) => {
      setPending(null)
      setAcknowledged(false)
      setLegacyAcknowledged(false)
      if (isApprovalRequired(error)) return
      if ((error as { status?: number })?.status === 409) {
        toast.error(
          'Another administrator changed these settings. Review the refreshed policy and try again.'
        )
        void query.refetch()
      } else if ((error as { status?: number })?.status === 400) {
        // A host policy pin is the usual cause; its detail names the checks.
        toast.error(
          (error as { detail?: string }).detail ??
            'Could not save Compose security settings.'
        )
        void query.refetch()
      } else {
        toast.error(
          'Could not save Compose security settings. Refresh and try again.'
        )
      }
    },
  })
  const canEdit = query.data?.can_edit ?? false
  const disabled = query.data?.policy.disabled_checks ?? []
  // Checks this server's host policy file pins stay enforced whatever the
  // project stores; an exception saved for one before the pin is inactive.
  const pinned = query.data?.host_pinned_checks ?? []
  const inactive = query.data?.inactive_exceptions ?? []
  const effective = effectiveDisabledChecks(disabled, pinned)
  const checks = query.data?.checks ?? []
  const filtered = filterComposeSecurityChecks(
    checks,
    effective,
    search,
    statusFilter
  )
  const groups = [...new Set(filtered.map((check) => check.group))]
  const saveCheck = (
    check: ComposeSecurityCheckDefinition,
    enforce: boolean
  ) => {
    if (!query.data || !query.data.can_edit) return
    const next = nextDisabledChecks(disabled, { id: check.id, enforce })
    mutation.mutate({
      path: { id: projectId },
      body: {
        policy: { disabled_checks: next },
        expected_policy: query.data.policy,
        acknowledge_risks: !enforce && acknowledged,
      },
    })
  }

  return (
    <Collapsible
      open={open}
      onOpenChange={setOpen}
      className="rounded-lg border"
      id="compose-security"
    >
      <CollapsibleTrigger asChild>
        <button
          type="button"
          className="flex w-full items-start gap-3 p-4 text-left"
        >
          <ShieldAlert className="mt-0.5 h-4 w-4 shrink-0 text-muted-foreground" />
          <span className="min-w-0 flex-1 space-y-1">
            <span className="block text-sm font-medium">
              Advanced security settings
            </span>
            <span className="block text-xs text-muted-foreground">
              For experienced administrators running trusted Docker Compose
              stacks. Disable individual checks only when you understand the
              access they allow.
            </span>
          </span>
          {effective.length > 0 && (
            <Badge variant="destructive">{effective.length} disabled</Badge>
          )}
          <ChevronDown
            className={`mt-0.5 h-4 w-4 shrink-0 transition-transform ${open ? 'rotate-180' : ''}`}
          />
        </button>
      </CollapsibleTrigger>
      {query.data?.legacy_migration_pending && (
        <p
          role="note"
          className="px-4 pb-4 text-sm text-amber-700 dark:text-amber-400"
        >
          This service has legacy “Disable sandbox” settings. They no longer
          apply to new deployments. Review and acknowledge the individual
          exceptions you need here before redeploying.
        </p>
      )}
      {inactive.length > 0 && (
        <p
          role="note"
          className="px-4 pb-4 text-sm text-amber-700 dark:text-amber-400"
        >
          {inactive.length === 1
            ? '1 saved exception no longer applies'
            : `${inactive.length} saved exceptions no longer apply`}
          : this server’s host policy keeps{' '}
          {inactive.length === 1 ? 'that check' : 'those checks'} enforced, so a
          deployment that needs {inactive.length === 1 ? 'it' : 'them'} is
          refused. {inactive.length === 1 ? 'It stays' : 'They stay'} saved and
          would apply again without the pin, unless removed below.
        </p>
      )}
      <CollapsibleContent className="space-y-4 border-t p-4">
        <p className="text-sm text-muted-foreground">
          Checks are enabled by default. Exceptions apply to this service on its
          next deployment and may expose the host or other services. Docker
          configuration validity and protection of Temps-generated files always
          remain enforced. Ordinary named volumes need no exception. These
          settings replace the former per-service “Disable sandbox” option;
          configure any required exceptions here before your next deployment.
        </p>
        {query.isPending && (
          <div className="space-y-2">
            <Skeleton className="h-9 w-full" />
            <Skeleton className="h-24 w-full" />
          </div>
        )}
        {query.isError && (
          <div
            role="alert"
            className="flex flex-wrap items-center gap-2 text-sm"
          >
            Could not load Compose security settings.
            <Button
              variant="outline"
              size="sm"
              onClick={() => void query.refetch()}
            >
              Retry
            </Button>
          </div>
        )}
        {query.data && (
          <>
            {!query.data.can_edit && (
              <p className="text-sm text-muted-foreground">
                Only instance administrators can change these settings.
              </p>
            )}
            {query.data.host_policy_notice && (
              <p role="note" className="text-sm text-muted-foreground">
                {query.data.host_policy_notice}
              </p>
            )}
            {query.data.legacy_migration_pending && canEdit && (
              <div className="space-y-2 rounded-md border p-3">
                <label className="flex items-start gap-2 text-sm">
                  <Checkbox
                    checked={legacyAcknowledged}
                    onCheckedChange={(checked) =>
                      setLegacyAcknowledged(checked === true)
                    }
                    disabled={mutation.isPending}
                  />
                  I have reviewed the exceptions this service needs for its next
                  deployment.
                </label>
                <Button
                  size="sm"
                  variant="outline"
                  disabled={!legacyAcknowledged || mutation.isPending}
                  onClick={() => {
                    if (!query.data) return
                    mutation.mutate({
                      path: { id: projectId },
                      body: {
                        // The stored policy, exceptions the host policy
                        // suspends included: this acknowledges the migration
                        // and changes nothing else.
                        policy: query.data.policy,
                        expected_policy: query.data.policy,
                        acknowledge_risks: false,
                        acknowledge_legacy_migration: true,
                      },
                    })
                  }}
                >
                  Complete legacy migration
                </Button>
              </div>
            )}
            <div className="flex flex-col gap-2 sm:flex-row">
              <Input
                aria-label="Search Compose security checks"
                placeholder="Search security checks…"
                value={search}
                onChange={(event) => setSearch(event.target.value)}
                className="sm:flex-1"
              />
              <Select
                value={statusFilter}
                onValueChange={(value) =>
                  setStatusFilter(value as SecurityCheckStatusFilter)
                }
              >
                <SelectTrigger
                  aria-label="Filter Compose security checks by status"
                  className="w-full sm:w-44"
                >
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="all">All checks</SelectItem>
                  <SelectItem value="enabled">Enabled</SelectItem>
                  <SelectItem value="disabled">Disabled</SelectItem>
                </SelectContent>
              </Select>
            </div>
            {filtered.length === 0 && (
              <p className="text-sm text-muted-foreground">
                No security checks match these filters.
              </p>
            )}
            {groups.map((group) => (
              <section key={group} aria-label={group} className="space-y-2">
                <h4 className="text-sm font-medium">{group}</h4>
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>Security check</TableHead>
                      <TableHead className="w-28 text-right">
                        Enforced
                      </TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {filtered
                      .filter((check) => check.group === group)
                      .map((check) => {
                        const hostState = composeCheckHostState(
                          check.id,
                          disabled,
                          pinned
                        )
                        const locked = hostState !== 'free'
                        const enforced = !effective.includes(check.id)
                        return (
                          <TableRow key={check.id}>
                            <TableCell className="whitespace-normal">
                              <label
                                htmlFor={`compose-check-${check.id}`}
                                className="text-sm font-medium"
                              >
                                {check.label}
                              </label>
                              <p className="mt-1 text-xs text-muted-foreground">
                                When disabled: {check.consequence}
                              </p>
                              {check.id === 'published_ports' ? (
                                <p className="mt-1 text-xs text-muted-foreground">
                                  To open one port, keep this on and use Public
                                  ports in the environment’s settings.
                                </p>
                              ) : null}
                            </TableCell>
                            <TableCell className="text-right">
                              <Switch
                                id={`compose-check-${check.id}`}
                                checked={enforced}
                                disabled={
                                  locked || !canEdit || mutation.isPending
                                }
                                title={
                                  locked
                                    ? 'Pinned by this server’s host policy'
                                    : undefined
                                }
                                onCheckedChange={(checked) => {
                                  if (checked) saveCheck(check, true)
                                  else {
                                    setAcknowledged(false)
                                    setPending(check)
                                  }
                                }}
                              />
                              <span
                                className={`mt-1 block text-xs ${enforced ? 'text-muted-foreground' : 'text-destructive'}`}
                              >
                                {checkStatusLabel(hostState, enforced)}
                              </span>
                              {hostState === 'inactive_exception' &&
                                canEdit && (
                                  <Button
                                    variant="link"
                                    size="sm"
                                    className="h-auto p-0 text-xs"
                                    aria-label={`Remove the saved exception for ${check.label}`}
                                    disabled={mutation.isPending}
                                    onClick={() => saveCheck(check, true)}
                                  >
                                    Remove exception
                                  </Button>
                                )}
                            </TableCell>
                          </TableRow>
                        )
                      })}
                  </TableBody>
                </Table>
              </section>
            ))}
          </>
        )}
      </CollapsibleContent>
      <AlertDialog
        open={pending !== null}
        onOpenChange={(value) => {
          if (!value && !mutation.isPending) {
            setPending(null)
            setAcknowledged(false)
          }
        }}
      >
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Disable this security check?</AlertDialogTitle>
            <AlertDialogDescription>
              {pending?.label}: {pending?.consequence} This applies to every
              Compose service in this stack on the next deployment. Other checks
              remain enforced.
            </AlertDialogDescription>
          </AlertDialogHeader>
          <div className="flex items-start gap-2">
            <Checkbox
              id="acknowledge-compose-security"
              checked={acknowledged}
              onCheckedChange={(value) => setAcknowledged(value === true)}
              disabled={mutation.isPending}
            />
            <label htmlFor="acknowledge-compose-security" className="text-sm">
              I trust this stack and understand that this exception can affect
              the host and other services.
            </label>
          </div>
          <AlertDialogFooter>
            <AlertDialogCancel disabled={mutation.isPending}>
              Keep enabled
            </AlertDialogCancel>
            <Button
              variant="destructive"
              disabled={!acknowledged || mutation.isPending}
              onClick={() => {
                if (pending) saveCheck(pending, false)
              }}
            >
              {mutation.isPending ? 'Saving…' : 'Disable check'}
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </Collapsible>
  )
}

function checkStatusLabel(
  hostState: ReturnType<typeof composeCheckHostState>,
  enforced: boolean
): string {
  if (hostState === 'pinned') return 'Pinned by host'
  if (hostState === 'inactive_exception') return 'Pinned · exception inactive'
  return enforced ? 'Enabled' : 'Disabled'
}
