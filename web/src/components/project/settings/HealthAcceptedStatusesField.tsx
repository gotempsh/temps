// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ChoiceList } from '@/components/ui/choice-list'
import {
  FormControl,
  FormDescription,
  FormField,
  FormItem,
  FormLabel,
  FormMessage,
} from '@/components/ui/form'
import { Input } from '@/components/ui/input'
import {
  acceptsServerErrors,
  splitAcceptedStatuses,
} from '@/lib/accepted-statuses'
import { Callout } from '@temps-sdk/ds'
import { useFormContext, useWatch } from 'react-hook-form'
import type { HealthProbeFormValues } from './health-probe'

const CHOICES = [
  {
    value: 'default' as const,
    label: 'Any response below 500 (default)',
    description: 'A redirect, a login or a 404 still means it is running.',
  },
  {
    value: 'success' as const,
    label: '2xx and 3xx',
    description: 'A 4xx counts as unhealthy.',
  },
  {
    value: 'only200' as const,
    label: 'Only 200',
    description: 'Anything else counts as unhealthy, redirects included.',
  },
  {
    value: 'custom' as const,
    label: 'Custom',
    description: 'The codes, classes and ranges you list.',
  },
]

/** Which status codes count as healthy for the continuous HTTP health check. */
export function HealthAcceptedStatusesField() {
  const { control } = useFormContext<HealthProbeFormValues>()
  const [preset, custom] = useWatch({
    control,
    name: ['acceptedPreset', 'acceptedCustom'],
  })
  const acceptsErrors =
    preset === 'custom' && acceptsServerErrors(splitAcceptedStatuses(custom))
  return (
    <div className="space-y-3">
      <FormField
        control={control}
        name="acceptedPreset"
        render={({ field }) => (
          <FormItem>
            <p className="text-sm font-medium">Healthy status codes</p>
            <ChoiceList
              label="Healthy status codes"
              value={field.value}
              onValueChange={field.onChange}
              choices={CHOICES}
            />
            <FormDescription>
              For the checks after a deployment, from the next deployment on.
            </FormDescription>
          </FormItem>
        )}
      />
      {preset === 'custom' ? (
        <FormField
          control={control}
          name="acceptedCustom"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Status codes</FormLabel>
              <FormControl>
                <Input
                  {...field}
                  placeholder="200-299, 401"
                  className="font-mono"
                />
              </FormControl>
              <FormMessage />
            </FormItem>
          )}
        />
      ) : null}
      {acceptsErrors ? (
        <Callout tone="warning" title="This list accepts server errors">
          The application stays healthy while it answers them, so an outage that
          shows up as one of these codes raises no alarm.
        </Callout>
      ) : null}
    </div>
  )
}
