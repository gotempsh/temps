// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getCredentialPolicyOptions,
  getCredentialPolicyQueryKey,
  getCredentialPolicyReportOptions,
  getCredentialPolicyReportQueryKey,
  updateCredentialPolicyMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  CredentialPolicy,
  CredentialPolicyReport,
  ReportedCredential,
} from '@/api/client'
import { zodResolver } from '@hookform/resolvers/zod'
import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { DataTable, type DataTableColumn } from '@temps-sdk/ds'
import { Loader2 } from 'lucide-react'
import { useState } from 'react'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'

import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { invalidateApiKeyQueries } from '@/lib/api-key-queries'
import { reportDates, reportDay } from './api-key-display'
import {
  DEFAULT_CREDENTIAL_POLICY,
  POLICY_MAX_DAYS,
  policyChanged,
  policySummary,
  policyUnreadable,
  samePolicy,
} from '@/lib/credential-policy'
import { announceMutationFailure } from '@/lib/mutation-error-toast'
import { extractProblemDetails } from '@/utils/errorHandling'
import { isForbiddenRead } from '@/lib/read-failure'
import {
  credentialPolicySchema,
  policyFormValues,
  policyRequest,
  type CredentialPolicyFormValues,
} from './credential-policy-form'

export const REPORT_PAGE_SIZE = 20

/**
 * The server-wide limits for API keys and project tokens, and the live ones
 * outside them. For instance administrators: the report names every user's
 * credentials.
 */
export function CredentialPolicyCard() {
  const policy = useQuery(getCredentialPolicyOptions())
  // Stored limits that do not parse cannot be read by anyone until they are
  // saved again, so that one failure still offers the form.
  const replacing = policy.data === undefined && policyUnreadable(policy.error)
  const canEdit = policy.data !== undefined || replacing
  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-base">Limits for everyone</CardTitle>
      </CardHeader>
      <CardContent className="space-y-6">
        {policy.isError && (
          <ReadFailure
            resource="Key limits"
            error={policy.error}
            cached={policy.data !== undefined}
            onRetry={
              isForbiddenRead(policy.error)
                ? undefined
                : () => void policy.refetch()
            }
            retrying={policy.isFetching}
          />
        )}
        {policy.isLoading && <Skeleton className="h-28 w-full" />}
        {/* Never keyed by what was read, and kept when a refresh fails: either
            would throw away what the administrator was typing. */}
        {canEdit && (
          <CredentialPolicyForm policy={policy.data} replacing={replacing} />
        )}
        {policy.data !== undefined && <CredentialReport />}
      </CardContent>
    </Card>
  )
}

function CredentialPolicyForm({
  policy,
  replacing,
}: {
  /** `undefined` when the stored limits cannot be read. */
  policy: CredentialPolicy | undefined
  /** Saving replaces limits nobody could read, so there is no change to wait for. */
  replacing: boolean
}) {
  const queryClient = useQueryClient()
  const form = useForm<CredentialPolicyFormValues>({
    resolver: zodResolver(credentialPolicySchema),
    mode: 'onChange',
    // What another administrator saved in the meantime reaches the fields
    // nobody is editing here; an unsaved edit stays.
    values: policyFormValues(policy ?? DEFAULT_CREDENTIAL_POLICY),
    resetOptions: { keepDirtyValues: true },
  })
  const { errors, isDirty } = form.formState
  // The stored limits this form was last brought in line with. When a newer
  // read arrives while nothing is typed, the form simply follows it. When
  // something is typed, the form keeps it over the field another
  // administrator may just have changed, so their change would be replaced
  // without ever having been on screen: the base stays, and for as long as
  // the stored limits differ from it the form names them above the button.
  //
  // "Something is typed" is read from the fields against the base, not from
  // the form's dirty flag, which drops for a moment each time the form takes
  // refreshed values.
  const [draftBase, setDraftBase] = useState(policy)
  const [lastRead, setLastRead] = useState(policy)
  const shown = useWatch({ control: form.control })
  const base = policyFormValues(draftBase ?? DEFAULT_CREDENTIAL_POLICY)
  const typed =
    shown.maxLifetimeDays !== base.maxLifetimeDays ||
    shown.unusedWarningDays !== base.unusedWarningDays ||
    shown.requireExpiry !== base.requireExpiry
  if (lastRead !== policy) {
    setLastRead(policy)
    if (!typed) setDraftBase(policy)
  }
  const overtaken =
    draftBase !== undefined &&
    policy !== undefined &&
    !samePolicy(draftBase, policy)
  const hasMaximum = (shown.maxLifetimeDays ?? '').trim() !== ''

  const update = useMutation({
    ...updateCredentialPolicyMutation(),
    meta: { errorTitle: 'Failed to save the key limits' },
    onSuccess: (saved) => {
      queryClient.setQueryData(getCredentialPolicyOptions().queryKey, saved)
      form.reset(policyFormValues(saved))
      setDraftBase(saved)
      void queryClient.invalidateQueries({
        queryKey: getCredentialPolicyReportQueryKey(),
      })
      void invalidateApiKeyQueries(queryClient)
      toast.success('Key limits saved')
    },
    onError: (error, _variables, _onMutateResult, context) => {
      // Someone stored other limits after these were read, and nothing was
      // written. Theirs are fetched: the form then names them above the
      // button, and what was typed stays, to be checked and saved again.
      if (policyChanged(error)) {
        void queryClient.invalidateQueries({
          queryKey: getCredentialPolicyQueryKey(),
        })
        toast.error('Key limits changed meanwhile', {
          description: 'Nothing was saved. Check them, then save again.',
        })
        return
      }
      // A handler here replaces the app-wide one, which announces failures.
      announceMutationFailure(extractProblemDetails(error) ?? {}, context)
    },
  })

  return (
    <form
      noValidate
      className="space-y-4"
      onSubmit={form.handleSubmit((values) =>
        update.mutate({ body: policyRequest(values, policy) })
      )}
    >
      {replacing && (
        <p className="text-sm text-muted-foreground">
          Saving replaces the stored limits, which cannot be read.
        </p>
      )}
      {/* Locked while a save is on its way: what is typed then would be
          replaced by the answer. */}
      <fieldset
        disabled={update.isPending}
        className="m-0 min-w-0 space-y-4 border-0 p-0"
      >
        <div className="grid gap-4 sm:grid-cols-2">
          <DaysField
            id="policy-max-lifetime"
            label="Longest lifetime (days)"
            placeholder="No limit"
            error={errors.maxLifetimeDays?.message}
            {...form.register('maxLifetimeDays')}
          />
          <DaysField
            id="policy-unused-warning"
            label="Warn when unused for (days)"
            placeholder="Never"
            error={errors.unusedWarningDays?.message}
            {...form.register('unusedWarningDays')}
          />
        </div>
        <Controller
          control={form.control}
          name="requireExpiry"
          render={({ field }) => (
            <div className="flex items-center gap-3">
              <Switch
                id="policy-require-expiry"
                // A longest lifetime cannot hold for a key that never ends.
                checked={hasMaximum || field.value}
                disabled={hasMaximum || update.isPending}
                onCheckedChange={field.onChange}
              />
              <Label htmlFor="policy-require-expiry">
                Every key and token must expire
              </Label>
            </div>
          )}
        />
      </fieldset>
      {overtaken && (
        <Alert aria-live="polite">
          <AlertDescription>
            Someone else changed the limits while you were editing. They are
            now: {policySummary(policy)}. Check your changes before saving.
          </AlertDescription>
        </Alert>
      )}
      <div className="flex flex-wrap items-center gap-3">
        <Button
          type="submit"
          size="sm"
          disabled={(!isDirty && !replacing) || update.isPending}
        >
          {update.isPending && (
            <Loader2 className="mr-2 h-4 w-4 animate-spin" aria-hidden />
          )}
          Save limits
        </Button>
        <p className="text-xs text-muted-foreground">
          Existing keys keep working and are listed below.
        </p>
      </div>
    </form>
  )
}

function DaysField({
  id,
  label,
  error,
  ...input
}: { id: string; label: string; error?: string } & React.ComponentProps<
  typeof Input
>) {
  return (
    <div className="space-y-2">
      <Label htmlFor={id}>{label}</Label>
      <Input
        id={id}
        type="number"
        inputMode="numeric"
        min={1}
        max={POLICY_MAX_DAYS}
        aria-invalid={error !== undefined}
        aria-describedby={error ? `${id}-error` : undefined}
        {...input}
      />
      {error && (
        <p id={`${id}-error`} role="alert" className="text-xs text-destructive">
          {error}
        </p>
      )}
    </div>
  )
}

const REPORT_COLUMNS: DataTableColumn<ReportedCredential>[] = [
  {
    key: 'name',
    header: 'Name',
    render: (row) => (
      <div className="min-w-0">
        <div className="font-medium [overflow-wrap:anywhere]">{row.name}</div>
        <div className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
          {row.kind === 'project_token'
            ? `Token of ${row.project_name ?? `project #${row.project_id}`}`
            : 'API key'}
          {row.user_email && ` · ${row.user_email}`}
        </div>
        {/* What the two date columns say, where they are hidden. */}
        <div className="text-xs text-muted-foreground @3xl:hidden">
          {reportDates(row)}
        </div>
      </div>
    ),
  },
  {
    key: 'why',
    header: 'Why',
    render: (row) => (
      <div className="flex flex-wrap gap-1">
        {row.outside_policy && (
          <Badge variant="outline">
            {row.expires_at ? 'Lives too long' : 'Never expires'}
          </Badge>
        )}
        {row.unused && <Badge variant="outline">Unused</Badge>}
      </div>
    ),
  },
  {
    key: 'last_used_at',
    header: 'Last used',
    className: 'hidden @3xl:table-cell',
    render: (row) => reportDay(row.last_used_at),
  },
  {
    key: 'expires_at',
    header: 'Expires',
    className: 'hidden @3xl:table-cell',
    render: (row) => reportDay(row.expires_at),
  },
]

function CredentialReport() {
  const [page, setPage] = useState(1)
  const report = useQuery({
    ...getCredentialPolicyReportOptions({
      query: { page, page_size: REPORT_PAGE_SIZE },
    }),
    placeholderData: keepPreviousData,
  })
  // The last page that loaded. When a request for another page fails,
  // react-query drops the placeholder, so the table and pager keep this page
  // and the administrator can go back to rows that did load.
  const [lastLoaded, setLastLoaded] = useState<
    { page: number; data: CredentialPolicyReport } | undefined
  >(undefined)
  if (
    report.data &&
    !report.isPlaceholderData &&
    report.data !== lastLoaded?.data
  )
    setLastLoaded({ page, data: report.data })
  const shown = report.data
    ? { page, data: report.data }
    : report.isError
      ? lastLoaded
      : undefined
  const total = shown?.data.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / REPORT_PAGE_SIZE))
  if (report.data && !report.isPlaceholderData && page > totalPages)
    setPage(totalPages)

  if (report.isLoading) return <Skeleton className="h-16 w-full" />
  const failure = report.isError && (
    <ReadFailure
      resource="Keys to look at"
      error={report.error}
      cached={shown !== undefined}
      onRetry={
        isForbiddenRead(report.error) ? undefined : () => void report.refetch()
      }
      retrying={report.isFetching}
    />
  )
  if (!shown) return failure || null
  if (total === 0)
    return (
      <div className="space-y-2">
        {failure}
        <p className="text-sm text-muted-foreground">
          No key or token is outside these limits or unused.
        </p>
      </div>
    )
  return (
    <div className="@container space-y-2">
      {failure}
      <h3 className="text-sm font-medium">
        {`To look at: ${shown.data.outside_policy} outside the limits, ${shown.data.unused} unused`}
      </h3>
      <DataTable<ReportedCredential>
        columns={REPORT_COLUMNS}
        rows={shown.data.credentials}
        rowKey={(row) => `${row.kind}-${row.id}`}
        isLoading={report.isPlaceholderData}
        pagination={
          total > REPORT_PAGE_SIZE
            ? {
                page: shown.page,
                pageSize: REPORT_PAGE_SIZE,
                total,
                totalPages,
                onPageChange: setPage,
                ariaLabel: 'Pages of keys to look at',
              }
            : undefined
        }
      />
    </div>
  )
}
