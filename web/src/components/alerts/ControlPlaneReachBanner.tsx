// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { zodResolver } from '@hookform/resolvers/zod'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Unplug } from 'lucide-react'
import { useState } from 'react'
import { useForm } from 'react-hook-form'
import { Link, useLocation } from 'react-router'
import { toast } from 'sonner'
import {
  getControlPlaneReachOptions,
  getControlPlaneReachQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useSettings, useUpdateSettings } from '@/hooks/useSettings'
import {
  addressNeedsSetting,
  externalUrlSchema,
  reachBannerDismissKey,
  showsReachBanner,
  suggestedExternalUrl,
  TEMPS_ADDRESS_SETTINGS_PATH,
  type ExternalUrlFormData,
  REACH_REFETCH_INTERVAL_MS,
} from '@/lib/control-plane-reach'
import { ROUTE_FAILURE_IGNORE } from '@/lib/route-query-failures'

function wasDismissed(alarmId: number | null | undefined): boolean {
  if (alarmId == null) return false
  try {
    return localStorage.getItem(reachBannerDismissKey(alarmId)) === 'true'
  } catch {
    return false
  }
}

/**
 * App-wide alert shown while deployed containers cannot reach Temps: their
 * calls to the Temps API, their telemetry and their error reports are lost,
 * and nothing in the app says so. When the cause is the address containers
 * are given, an administrator fixes it here, in one step; otherwise the
 * banner says what was found and links the setting.
 *
 * Shown only while Temps has an alarm open about it, which it raises once a
 * deployed container is affected. "Not now" hides one episode of the alarm.
 */
export function ControlPlaneReachBanner() {
  const { pathname } = useLocation()
  const isAdmin = useIsInstanceAdmin()
  const queryClient = useQueryClient()
  const { data: reach } = useQuery({
    ...getControlPlaneReachOptions(),
    retry: false,
    staleTime: 60_000,
    // The monitor raises and clears the alarm on its own; a console left
    // open has to ask again to show either.
    refetchInterval: REACH_REFETCH_INTERVAL_MS,
    // A role that cannot read deployments is refused here, and an older
    // server has no such route: neither is a failure of the page.
    meta: { routeFailure: ROUTE_FAILURE_IGNORE },
  })
  // Saving needs the settings revision, which only administrators can read.
  useSettings()
  const updateSettings = useUpdateSettings()
  const [dismissedAlarm, setDismissedAlarm] = useState<number | null>(null)
  const {
    register,
    handleSubmit,
    formState: { errors, isSubmitting },
  } = useForm<ExternalUrlFormData>({
    resolver: zodResolver(externalUrlSchema),
    defaultValues: {
      external_url: suggestedExternalUrl(
        typeof window === 'undefined' ? undefined : window.location.origin
      ),
    },
  })

  if (!reach || !showsReachBanner(reach, pathname)) return null
  if (dismissedAlarm === reach.alarm_id || wasDismissed(reach.alarm_id))
    return null

  const onSubmit = async ({ external_url }: ExternalUrlFormData) => {
    try {
      await updateSettings.mutateAsync({ external_url })
      await queryClient.invalidateQueries({
        queryKey: getControlPlaneReachQueryKey(),
      })
      toast.success('External URL saved', {
        description:
          'Redeploy the apps that call Temps, send telemetry or report errors so they get the new address.',
      })
    } catch {
      // `useUpdateSettings` already raised the error toast; the banner stays
      // so the address can be corrected and sent again.
    }
  }
  const dismiss = () => {
    if (reach.alarm_id == null) return
    try {
      localStorage.setItem(reachBannerDismissKey(reach.alarm_id), 'true')
    } catch {
      /* Still dismiss for this visit. */
    }
    setDismissedAlarm(reach.alarm_id)
  }

  const saving = isSubmitting || updateSettings.isPending
  const canFixHere = isAdmin && addressNeedsSetting(reach)
  const urlError = errors.external_url?.message

  return (
    <form
      onSubmit={handleSubmit(onSubmit)}
      noValidate
      role="alert"
      className="flex flex-col gap-2 border-b border-amber-200 bg-amber-50/70 px-4 py-2 text-sm text-amber-950 sm:flex-row sm:flex-wrap sm:items-center dark:border-amber-900/60 dark:bg-amber-950/20 dark:text-amber-100"
    >
      <div className="flex min-w-0 flex-1 items-start gap-2">
        <Unplug className="mt-0.5 size-4 shrink-0 text-amber-700 dark:text-amber-300" />
        <div className="min-w-0">
          <p>
            <span className="font-medium">
              Deployed apps cannot reach Temps
            </span>
            <span className="text-amber-900/90 dark:text-amber-100/90">
              {' '}
              — their calls to the Temps API, telemetry and error reports are
              not arriving.{' '}
              {isAdmin ? (
                <Link
                  to={TEMPS_ADDRESS_SETTINGS_PATH}
                  className="font-medium underline-offset-2 hover:underline"
                >
                  Open settings
                </Link>
              ) : (
                'Ask an administrator to change the external URL.'
              )}
            </span>
          </p>
          <details className="text-xs text-amber-900/90 dark:text-amber-100/90">
            <summary className="cursor-pointer">Why?</summary>
            <p className="mt-1 [overflow-wrap:anywhere]">{reach.reason}</p>
            {reach.fix && (
              <p className="mt-1 [overflow-wrap:anywhere]">{reach.fix}</p>
            )}
          </details>
        </div>
      </div>
      <div className="flex w-full items-center gap-2 sm:w-auto">
        {canFixHere && (
          <>
            <Input
              type="url"
              inputMode="url"
              aria-label="External URL"
              aria-invalid={urlError ? true : undefined}
              aria-describedby={
                urlError ? 'control-plane-reach-url-error' : undefined
              }
              placeholder="https://temps.your-domain.com"
              disabled={saving}
              className="h-8 min-w-0 flex-1 bg-background sm:w-64 sm:flex-none"
              {...register('external_url')}
            />
            <Button type="submit" size="sm" disabled={saving}>
              {saving ? 'Saving…' : 'Save address'}
            </Button>
          </>
        )}
        <Button type="button" size="sm" variant="ghost" onClick={dismiss}>
          Not now
        </Button>
      </div>
      {canFixHere && urlError && (
        <p
          id="control-plane-reach-url-error"
          className="text-xs text-destructive sm:basis-full"
        >
          {urlError}
        </p>
      )}
    </form>
  )
}
