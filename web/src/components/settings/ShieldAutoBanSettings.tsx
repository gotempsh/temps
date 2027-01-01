// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getShieldSettingsQueryKey,
  previewShieldAutoBanOptions,
  updateShieldSettingsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type { ShieldSettings } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { useDebounce } from '@/hooks/useDebounce'
import {
  autoBanFromForm,
  autoBanSchema,
  autoBanToForm,
  BAN_UNITS,
  banSchedule,
  fmtBanLength,
  probeThresholdSchema,
  type AutoBanForm,
} from '@/lib/shield-auto-ban'
import { problemDetail } from '@/lib/api-problem'
import { zodResolver } from '@hookform/resolvers/zod'
import { Callout, SaveRow } from '@temps-sdk/ds'
import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query'
import { useEffect, type ReactNode } from 'react'
import { Controller, useForm, useWatch, type Control } from 'react-hook-form'
import { toast } from 'sonner'

/**
 * Automatic bans (ADR 066 D9): the switch, when an address is banned and for
 * how long, each ban longer than the last. The switch saves at once; the rest
 * saves together. Off by default, with what it would have done shown first.
 */
export function ShieldAutoBanSettings({
  settings,
}: {
  settings: ShieldSettings
}) {
  const queryClient = useQueryClient()
  const { auto_ban, share_observations: learning } = settings
  const form = useForm<AutoBanForm>({
    resolver: zodResolver(autoBanSchema),
    defaultValues: autoBanToForm(auto_ban),
    mode: 'onChange',
  })
  const { register, control, handleSubmit, reset, formState } = form
  const { errors, isDirty } = formState

  // A refetch brings the stored values without discarding a field being
  // edited; a save resets explicitly below.
  useEffect(() => {
    reset(autoBanToForm(auto_ban), { keepDirtyValues: true })
  }, [auto_ban, reset])

  const store = (saved: ShieldSettings) =>
    queryClient.setQueryData(getShieldSettingsQueryKey(), saved)
  // Two saves can answer out of order, and each answer holds every setting:
  // what is stored is read again once a save is over, so an older answer
  // that arrives last does not stay on screen.
  const reread = () =>
    queryClient.invalidateQueries({ queryKey: getShieldSettingsQueryKey() })
  const toggle = useMutation({
    ...updateShieldSettingsMutation(),
    meta: { errorTitle: 'Failed to change automatic bans' },
    onSettled: reread,
    onSuccess: (saved) => {
      store(saved)
      toast.success(
        saved.auto_ban.enabled
          ? 'Shield now bans attackers automatically'
          : 'Automatic bans are off; running ones end within a minute'
      )
    },
  })
  const save = useMutation({
    ...updateShieldSettingsMutation(),
    meta: { errorTitle: 'Failed to save automatic bans' },
    onSettled: reread,
    onSuccess: (saved) => {
      store(saved)
      reset(autoBanToForm(saved.auto_ban))
      toast.success('Automatic ban settings saved')
    },
  })

  const values = autoBanSchema.safeParse(useWatch({ control }))
  // The preview counts for the threshold as typed, whatever else in the
  // form still needs fixing.
  const probes = probeThresholdSchema.safeParse(
    useWatch({ control, name: 'probe_threshold' })
  )
  const schedule = values.success
    ? banSchedule(autoBanFromForm(values.data))
    : null

  return (
    <form
      onSubmit={handleSubmit((data) =>
        save.mutate({ body: { auto_ban: autoBanFromForm(data) } })
      )}
      className="space-y-4"
      noValidate
    >
      <div className="flex items-start justify-between gap-4">
        <div className="space-y-0.5">
          <Label htmlFor="shield-auto-ban">Ban attackers automatically</Label>
          <p className="text-sm text-muted-foreground">
            {learning
              ? 'Bans an address on its first known exploit, or once it probes for secrets often enough. Each ban lasts longer than the one before.'
              : 'Needs learning from attacks, above, turned on.'}
          </p>
        </div>
        <Switch
          id="shield-auto-ban"
          checked={auto_ban.enabled}
          disabled={toggle.isPending || (!learning && !auto_ban.enabled)}
          onCheckedChange={(enabled) =>
            toggle.mutate({ body: { auto_ban: { enabled } } })
          }
        />
      </div>

      {learning && (
        <AutoBanPreview
          threshold={probes.success ? probes.data : undefined}
          enabled={auto_ban.enabled}
        />
      )}

      <fieldset
        disabled={save.isPending}
        className="grid min-w-0 grid-cols-1 gap-4 sm:grid-cols-2"
      >
        <Field
          id="shield-probe-threshold"
          label="Secret probes to ban"
          hint="Within an hour, such as requests for /.env."
          error={errors.probe_threshold?.message}
        >
          <Input
            id="shield-probe-threshold"
            type="number"
            min={1}
            max={1000}
            aria-invalid={!!errors.probe_threshold}
            aria-describedby="shield-probe-threshold-note"
            {...register('probe_threshold', { valueAsNumber: true })}
          />
        </Field>
        <Field
          id="shield-first-ban"
          label="First ban"
          error={errors.first_ban?.amount?.message}
        >
          <BanLengthInput
            id="shield-first-ban"
            name="first_ban"
            unitLabel="First ban unit"
            control={control}
            invalid={!!errors.first_ban}
            onUnit={() => void form.trigger('max_ban')}
          />
        </Field>
        <Field
          id="shield-backoff"
          label="Multiply each ban by"
          hint="1 keeps every ban the same length."
          error={errors.backoff_multiplier?.message}
        >
          <Input
            id="shield-backoff"
            type="number"
            min={1}
            max={100}
            aria-invalid={!!errors.backoff_multiplier}
            aria-describedby="shield-backoff-note"
            {...register('backoff_multiplier', { valueAsNumber: true })}
          />
        </Field>
        <Field
          id="shield-max-ban"
          label="Longest ban"
          error={errors.max_ban?.amount?.message}
        >
          <BanLengthInput
            id="shield-max-ban"
            name="max_ban"
            unitLabel="Longest ban unit"
            control={control}
            invalid={!!errors.max_ban}
          />
        </Field>
        <Field
          id="shield-forget-after"
          label="Forget after (days)"
          hint="An address quiet for this long starts again at the first ban."
          error={errors.forget_after_days?.message}
        >
          <Input
            id="shield-forget-after"
            type="number"
            min={1}
            max={365}
            aria-invalid={!!errors.forget_after_days}
            aria-describedby="shield-forget-after-note"
            {...register('forget_after_days', { valueAsNumber: true })}
          />
        </Field>
        <div className="space-y-2" aria-live="polite">
          <p className="text-sm font-medium">Bans in a row last</p>
          <p className="text-sm" data-testid="ban-schedule">
            {schedule
              ? [
                  ...schedule.minutes.map(fmtBanLength),
                  ...(schedule.capped ? [] : ['…']),
                ].join(' → ')
              : '—'}
          </p>
        </div>
      </fieldset>

      <SaveRow
        dirty={isDirty}
        saving={save.isPending}
        disabled={!values.success}
        hint={
          save.isError ? (
            <span role="alert" className="text-destructive">
              {problemDetail(
                save.error,
                'Automatic ban settings were not saved'
              )}
            </span>
          ) : undefined
        }
      />
    </form>
  )
}

/** A label, its control, and the hint or the problem with what was typed. */
function Field({
  id,
  label,
  hint,
  error,
  children,
}: {
  id: string
  label: string
  hint?: string
  error?: string
  children: ReactNode
}) {
  return (
    <div className="min-w-0 space-y-2">
      <Label htmlFor={id}>{label}</Label>
      {children}
      {(error ?? hint) && (
        <p
          id={`${id}-note`}
          className={
            error ? 'text-xs text-destructive' : 'text-xs text-muted-foreground'
          }
        >
          {error ?? hint}
        </p>
      )}
    </div>
  )
}

/** A number and its unit. */
function BanLengthInput({
  id,
  name,
  unitLabel,
  control,
  invalid,
  onUnit,
}: {
  id: string
  name: 'first_ban' | 'max_ban'
  unitLabel: string
  control: Control<AutoBanForm>
  invalid: boolean
  onUnit?: () => void
}) {
  return (
    <div className="flex gap-2">
      <Controller
        control={control}
        name={`${name}.amount`}
        render={({ field }) => (
          <Input
            id={id}
            type="number"
            min={1}
            className="min-w-0 flex-1"
            aria-invalid={invalid}
            aria-describedby={`${id}-note`}
            ref={field.ref}
            name={field.name}
            onBlur={field.onBlur}
            value={Number.isNaN(field.value) ? '' : field.value}
            onChange={(event) => {
              field.onChange(event.target.valueAsNumber)
              onUnit?.()
            }}
          />
        )}
      />
      <Controller
        control={control}
        name={`${name}.unit`}
        render={({ field }) => (
          <Select
            value={field.value}
            onValueChange={(unit) => {
              field.onChange(unit)
              onUnit?.()
            }}
          >
            <SelectTrigger className="w-28 shrink-0" aria-label={unitLabel}>
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {BAN_UNITS.map((unit) => (
                <SelectItem key={unit.value} value={unit.value}>
                  {unit.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        )}
      />
    </div>
  )
}

/** What this threshold would have banned lately, and where a ban acts. */
function AutoBanPreview({
  threshold,
  enabled,
}: {
  threshold: number | undefined
  enabled: boolean
}) {
  const settled = useDebounce(threshold, 400)
  const preview = useQuery({
    ...previewShieldAutoBanOptions({ query: { probe_threshold: settled } }),
    enabled: settled !== undefined,
    placeholderData: keepPreviousData,
  })
  // Nothing is counted for a threshold that cannot be saved, and the count
  // of the one typed before is not this one's.
  if (threshold === undefined) {
    return (
      <p role="status" className="text-sm text-muted-foreground">
        A threshold from 1 to 1,000 shows what it would have banned.
      </p>
    )
  }
  if (preview.isError && !preview.data) {
    return (
      <p className="flex flex-wrap items-center gap-2 text-sm text-muted-foreground">
        Could not count what this would have banned.
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={preview.isFetching}
          onClick={() => void preview.refetch()}
        >
          Retry
        </Button>
      </p>
    )
  }
  const data = preview.data
  if (!data) {
    return (
      <p role="status" className="text-sm text-muted-foreground">
        Counting what this would have banned…
      </p>
    )
  }
  // A count kept from the threshold typed before is not this one's.
  if (data.probe_threshold !== threshold) {
    return (
      <p role="status" className="text-sm text-muted-foreground">
        Counting what a threshold of {threshold.toLocaleString()} would have
        banned…
      </p>
    )
  }
  const count = `${data.addresses.toLocaleString()}${data.truncated ? '+' : ''}`
  return (
    // On, with nothing to act on, reads as protected when it is not.
    <Callout
      tone={enabled && data.enforcing_environments === 0 ? 'warning' : 'info'}
      title={
        <>
          {enabled ? 'With these settings, ' : 'Turned on, '}
          Shield would have banned{' '}
          <span>
            {count} {data.addresses === 1 ? 'address' : 'addresses'}
          </span>{' '}
          in the last {data.days} days
        </>
      }
    >
      {data.enforcing_environments === 0
        ? 'No environment is in selective or attack mode, so a ban is only recorded and stops nobody. Change a service’s Shield mode in its Security settings.'
        : `Bans apply in ${data.enforcing_environments.toLocaleString()} of ${data.total_environments.toLocaleString()} environments: those in selective or attack mode. Clients that look like browsers or search crawlers, and addresses many people share, are challenged, not blocked.`}
    </Callout>
  )
}
