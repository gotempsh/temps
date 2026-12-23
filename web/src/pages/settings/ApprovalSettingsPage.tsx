// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { useEffect } from 'react'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { z } from 'zod'

import { Callout, PageHeader, SaveRow, SettingsGroup } from '@temps-sdk/ds'
import {
  getApprovalSettingsOptions,
  updateApprovalSettingsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { ApprovalSettingsResponse } from '@/api/client/types.gen'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import {
  APPROVAL_REQUESTS_PATH,
  APPROVER_MFA_MIN_AGE_HOURS,
  REFUSED_WHILE_ON,
  REQUEST_TTL_HOURS,
  isApprovalRequired,
} from '@/lib/approvals'

const formSchema = z.object({
  enabled: z.boolean(),
  approver_mfa_min_age_hours: z
    .number({ error: 'Enter a number' })
    .int()
    .min(APPROVER_MFA_MIN_AGE_HOURS.min)
    .max(APPROVER_MFA_MIN_AGE_HOURS.max),
  request_ttl_hours: z
    .number({ error: 'Enter a number' })
    .int()
    .min(REQUEST_TTL_HOURS.min)
    .max(REQUEST_TTL_HOURS.max),
})

type FormData = z.infer<typeof formSchema>

const DEFAULTS: FormData = {
  enabled: false,
  approver_mfa_min_age_hours: APPROVER_MFA_MIN_AGE_HOURS.default,
  request_ttl_hours: REQUEST_TTL_HOURS.default,
}

function toFormData(settings: ApprovalSettingsResponse | undefined): FormData {
  if (!settings) return DEFAULTS
  return {
    enabled: settings.enabled,
    approver_mfa_min_age_hours: settings.approver_mfa_min_age_hours,
    request_ttl_hours: settings.request_ttl_hours,
  }
}

/**
 * Second-person approvals (ADR-136): whether the gated changes wait for
 * another administrator, who may approve, and for how long a request stands.
 * While approvals are on, saving this form is itself held for approval.
 * Route: /settings/approvals/settings.
 */
export function ApprovalSettingsPage() {
  const { setBreadcrumbs } = useBreadcrumbs()
  const queryClient = useQueryClient()
  const settings = useQuery({ ...getApprovalSettingsOptions() })
  const save = useMutation({
    ...updateApprovalSettingsMutation(),
    meta: { errorTitle: 'Failed to save approval settings' },
  })

  const {
    register,
    control,
    handleSubmit,
    formState: { isDirty, isSubmitting, errors },
    reset,
  } = useForm<FormData>({
    resolver: zodResolver(formSchema),
    defaultValues: toFormData(settings.data),
  })

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Approvals', href: APPROVAL_REQUESTS_PATH },
      { label: 'Settings' },
    ])
  }, [setBreadcrumbs])

  usePageTitle('Approval settings')

  // A refetch (a reconnect, another save's refresh) brings the stored values
  // without discarding a field being edited; a save resets explicitly below.
  useEffect(() => {
    if (settings.data)
      reset(toFormData(settings.data), { keepDirtyValues: true })
  }, [settings.data, reset])

  const enabled = useWatch({ control, name: 'enabled' })

  const onSubmit = async (data: FormData) => {
    try {
      const saved = await save.mutateAsync({ body: data })
      reset(toFormData(saved))
      toast.success(
        saved.enabled ? 'Approvals are on' : 'Approval settings saved'
      )
    } catch (error) {
      // Held for a second person: nothing was saved, so show what is stored.
      // The app's mutation handler has already said the change was sent.
      if (isApprovalRequired(error)) reset(toFormData(settings.data))
      // Any other failure is reported by the same handler; the form keeps
      // what was typed so it can be corrected and saved again.
    } finally {
      void queryClient.invalidateQueries()
    }
  }

  if (settings.isPending) {
    return (
      <div className="space-y-10">
        <Skeleton className="h-8 w-48" />
        {[0, 1].map((i) => (
          <div key={i} className="grid gap-5 md:grid-cols-[1fr_2fr] md:gap-10">
            <Skeleton className="h-5 w-40" />
            <Skeleton className="h-24 w-full" />
          </div>
        ))}
      </div>
    )
  }

  if (settings.isError || !settings.data) {
    return (
      <ReadFailure
        resource="Approval settings"
        error={settings.error}
        cached={false}
        onRetry={() => settings.refetch()}
        retrying={settings.isFetching}
      />
    )
  }

  const stored = settings.data
  const readOnly = !stored.can_edit
  const noApprover = !stored.enabled && stored.other_eligible_approvers === 0

  return (
    <form onSubmit={handleSubmit(onSubmit)} className="space-y-10">
      <PageHeader title="Approval settings" />
      {/* Locked while saving: the form resets to the saved values when the
          save completes, so edits made meanwhile would be lost. */}
      <fieldset
        disabled={isSubmitting || readOnly}
        className="min-w-0 max-w-5xl space-y-10 disabled:opacity-70"
      >
        {readOnly && (
          <Callout tone="info" title="Only an administrator can change these">
            You can see how approvals are set up, not change it.
          </Callout>
        )}
        <SettingsGroup
          title="Second-person approval"
          description={`Saved state: ${stored.enabled ? 'on' : 'off'}.`}
        >
          <div className="flex items-start justify-between gap-4">
            <div className="space-y-1">
              <Label htmlFor="approvals-enabled">
                Require a second administrator
              </Label>
              <p className="text-xs text-muted-foreground">
                Creating a project, changing a project’s repository or branch,
                letting a project skip Compose security checks, deploying to,
                promoting into or rolling back a protected environment, and
                creating, promoting or resetting an account wait for another
                administrator’s approval, whoever asks: a person, an API key or
                the CLI.
              </p>
            </div>
            <Controller
              control={control}
              name="enabled"
              render={({ field }) => (
                <Switch
                  id="approvals-enabled"
                  checked={field.value}
                  onCheckedChange={field.onChange}
                />
              )}
            />
          </div>

          {noApprover && (
            <Callout tone="warning" title="Nobody else could approve yet">
              Turning approvals on needs another administrator who has had both
              the role and two-factor authentication in Temps for{' '}
              {stored.approver_mfa_min_age_hours} hours, the age set below, or
              the first request could never be approved. An administrator who
              was ever shown your password by an approved reset, or you theirs, does
              not count.{' '}
              <Link
                to="/settings/users"
                className="font-medium text-foreground underline"
              >
                Users
              </Link>
            </Callout>
          )}

          {stored.enabled && (
            <Callout tone="info" title="Changes here need approval">
              While approvals are on, saving this page, including turning them
              off, is sent to another administrator first.
            </Callout>
          )}

          {enabled && (
            <div className="space-y-1 text-xs text-muted-foreground">
              <p>Refused while approvals are on, because they cannot wait:</p>
              <ul className="list-disc space-y-0.5 pl-5">
                {REFUSED_WHILE_ON.map((item) => (
                  <li key={item}>{item}</li>
                ))}
              </ul>
            </div>
          )}
        </SettingsGroup>

        <SettingsGroup title="Approvers and requests">
          <div className="grid gap-6 sm:grid-cols-2">
            <div className="space-y-2">
              <Label htmlFor="approvals-mfa-age">
                Approver waiting period (hours)
              </Label>
              <Input
                id="approvals-mfa-age"
                type="number"
                min={APPROVER_MFA_MIN_AGE_HOURS.min}
                max={APPROVER_MFA_MIN_AGE_HOURS.max}
                {...register('approver_mfa_min_age_hours', {
                  valueAsNumber: true,
                })}
              />
              <p className="text-xs text-muted-foreground">
                An account that became an administrator, or set up two-factor
                authentication, more recently than this cannot approve.{' '}
                {APPROVER_MFA_MIN_AGE_HOURS.min}–
                {APPROVER_MFA_MIN_AGE_HOURS.max}. Default{' '}
                {APPROVER_MFA_MIN_AGE_HOURS.default}.
              </p>
              {errors.approver_mfa_min_age_hours && (
                <p className="text-xs text-destructive">
                  Must be a whole number from {APPROVER_MFA_MIN_AGE_HOURS.min}{' '}
                  to {APPROVER_MFA_MIN_AGE_HOURS.max}
                </p>
              )}
            </div>
            <div className="space-y-2">
              <Label htmlFor="approvals-ttl">Request expiry (hours)</Label>
              <Input
                id="approvals-ttl"
                type="number"
                min={REQUEST_TTL_HOURS.min}
                max={REQUEST_TTL_HOURS.max}
                {...register('request_ttl_hours', { valueAsNumber: true })}
              />
              <p className="text-xs text-muted-foreground">
                A request nobody decides in this time expires and does not run.{' '}
                {REQUEST_TTL_HOURS.min}–{REQUEST_TTL_HOURS.max}. Default{' '}
                {REQUEST_TTL_HOURS.default}.
              </p>
              {errors.request_ttl_hours && (
                <p className="text-xs text-destructive">
                  Must be a whole number from {REQUEST_TTL_HOURS.min} to{' '}
                  {REQUEST_TTL_HOURS.max}
                </p>
              )}
            </div>
          </div>
        </SettingsGroup>
      </fieldset>

      {!readOnly && <SaveRow sticky dirty={isDirty} saving={isSubmitting} />}
    </form>
  )
}
