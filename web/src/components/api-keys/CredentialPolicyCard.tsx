// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getCredentialPolicyOptions,
  getCredentialPolicyReportOptions,
  getCredentialPolicyReportQueryKey,
  updateCredentialPolicyMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { CredentialPolicy, ReportedCredential } from '@/api/client'
import { zodResolver } from '@hookform/resolvers/zod'
import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { DataTable, type DataTableColumn } from '@temps-sdk/ds'
import { format } from 'date-fns'
import { Loader2 } from 'lucide-react'
import { useState } from 'react'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'

import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { invalidateApiKeyQueries } from '@/lib/api-key-queries'
import { POLICY_MAX_DAYS } from '@/lib/credential-policy'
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
  return (
    <Card>
      <CardHeader>
        <CardTitle className="text-base">Limits for everyone</CardTitle>
      </CardHeader>
      <CardContent className="space-y-6">
        {policy.isLoading ? (
          <Skeleton className="h-28 w-full" />
        ) : policy.isError || !policy.data ? (
          <ReadFailure
            resource="Key limits"
            error={policy.error}
            onRetry={
              isForbiddenRead(policy.error)
                ? undefined
                : () => void policy.refetch()
            }
            retrying={policy.isFetching}
          />
        ) : (
          <>
            <CredentialPolicyForm
              key={JSON.stringify(policy.data)}
              policy={policy.data}
            />
            <CredentialReport />
          </>
        )}
      </CardContent>
    </Card>
  )
}

function CredentialPolicyForm({ policy }: { policy: CredentialPolicy }) {
  const queryClient = useQueryClient()
  const form = useForm<CredentialPolicyFormValues>({
    resolver: zodResolver(credentialPolicySchema),
    mode: 'onChange',
    defaultValues: policyFormValues(policy),
  })
  const { errors, isDirty } = form.formState
  const maxLifetime = useWatch({
    control: form.control,
    name: 'maxLifetimeDays',
  })
  const hasMaximum = maxLifetime.trim() !== ''

  const update = useMutation({
    ...updateCredentialPolicyMutation(),
    meta: { errorTitle: 'Failed to save the key limits' },
    onSuccess: (saved) => {
      queryClient.setQueryData(getCredentialPolicyOptions().queryKey, saved)
      void queryClient.invalidateQueries({
        queryKey: getCredentialPolicyReportQueryKey(),
      })
      void invalidateApiKeyQueries(queryClient)
      toast.success('Key limits saved')
    },
  })

  return (
    <form
      noValidate
      className="space-y-4"
      onSubmit={form.handleSubmit((values) =>
        update.mutate({ body: policyRequest(values) })
      )}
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
              disabled={hasMaximum}
              onCheckedChange={field.onChange}
            />
            <Label htmlFor="policy-require-expiry">
              Every key and token must expire
            </Label>
          </div>
        )}
      />
      <div className="flex flex-wrap items-center gap-3">
        <Button type="submit" size="sm" disabled={!isDirty || update.isPending}>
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

function day(value: string | null | undefined): string {
  return value ? format(new Date(value), 'MMM d, yyyy') : 'Never'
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
    render: (row) => day(row.last_used_at),
  },
  {
    key: 'expires_at',
    header: 'Expires',
    className: 'hidden @3xl:table-cell',
    render: (row) => day(row.expires_at),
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
  const total = report.data?.total ?? 0
  const totalPages = Math.max(1, Math.ceil(total / REPORT_PAGE_SIZE))
  if (report.data && !report.isPlaceholderData && page > totalPages)
    setPage(totalPages)

  if (report.isLoading) return <Skeleton className="h-16 w-full" />
  if (report.isError || !report.data)
    return (
      <ReadFailure
        resource="Keys to look at"
        error={report.error}
        onRetry={
          isForbiddenRead(report.error)
            ? undefined
            : () => void report.refetch()
        }
        retrying={report.isFetching}
      />
    )
  if (total === 0)
    return (
      <p className="text-sm text-muted-foreground">
        No key or token is outside these limits or unused.
      </p>
    )
  return (
    <div className="@container space-y-2">
      <h3 className="text-sm font-medium">
        {`To look at: ${report.data.outside_policy} outside the limits, ${report.data.unused} unused`}
      </h3>
      <DataTable<ReportedCredential>
        columns={REPORT_COLUMNS}
        rows={report.data.credentials}
        rowKey={(row) => `${row.kind}-${row.id}`}
        isLoading={report.isPlaceholderData}
        pagination={
          total > REPORT_PAGE_SIZE
            ? {
                page,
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
