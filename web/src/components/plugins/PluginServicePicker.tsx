// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { useId, useState } from 'react'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Skeleton } from '@/components/ui/skeleton'

/** A service a plugin's permission can be limited to. */
export type PluginService = { id: number; name: string }

/** The services there are to choose from, as far as they are listed. */
export type PluginServiceList = {
  services: PluginService[]
  servicesLoading?: boolean
  servicesFailed?: boolean
  servicesTotal?: number
  /** What the list of services is narrowed to, by name. */
  servicesSearch?: string
  /** Narrow the list, so a service past the first ones can be chosen. */
  onServicesSearch?: (search: string) => void
  /** Names of services seen before, for a chosen one the list now hides. */
  serviceNames?: Record<number, string>
  /** A service was chosen, so its name can outlive this list. */
  onPick?: (service: PluginService) => void
}

/** Choose the services a permission of a plugin reaches. */
export function PluginServicePicker({
  chosen,
  onChange,
  max,
  disabled,
  services,
  servicesLoading,
  servicesFailed,
  servicesTotal,
  servicesSearch = '',
  onServicesSearch,
  serviceNames = {},
  onPick,
}: {
  chosen: number[]
  onChange: (chosen: number[]) => void
  /** How many can be chosen. */
  max: number
  disabled?: boolean
} & PluginServiceList) {
  const id = useId()
  // The names of the services chosen here, kept for when a search no longer
  // lists them.
  const [picked, setPicked] = useState<Record<number, string>>({})
  // What was chosen when the list opened comes first, and stays there while
  // it is changed, so nothing moves under the pointer.
  const [chosenBefore] = useState(() => new Set(chosen))
  // A chosen service that is not among those listed is still shown, so it
  // can be seen and removed.
  const all = [
    ...services,
    ...chosen
      .filter((service) => !services.some((entry) => entry.id === service))
      .map((service) => ({
        id: service,
        name: picked[service] ?? serviceNames[service] ?? `Service #${service}`,
      })),
  ]
  // While the list cannot be loaded, what is chosen still shows and can be
  // removed.
  const shown = servicesFailed
    ? all.filter((service) => chosen.includes(service.id))
    : all
  const listed = [
    ...shown.filter((service) => chosenBefore.has(service.id)),
    ...shown.filter((service) => !chosenBefore.has(service.id)),
  ]
  return (
    <>
      {onServicesSearch && (
        <Input
          type="search"
          aria-label="Search services"
          placeholder="Search services"
          className="w-full sm:w-64"
          value={servicesSearch}
          onChange={(event) => onServicesSearch(event.target.value)}
        />
      )}
      {servicesFailed && (
        <p role="alert" className="text-sm text-destructive">
          Services could not be listed, so no other can be chosen. Reload the
          page to try again.
        </p>
      )}
      {servicesLoading ? (
        <div role="status" aria-label="Loading services" className="space-y-2">
          {[0, 1, 2].map((row) => (
            <Skeleton key={row} className="h-5 w-48" />
          ))}
        </div>
      ) : listed.length === 0 && servicesFailed ? null : listed.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          {servicesSearch.trim() === ''
            ? 'There are no services yet.'
            : 'No service has that name.'}
        </p>
      ) : (
        <div className="grid max-h-72 gap-2 overflow-y-auto sm:grid-cols-2 lg:grid-cols-3">
          {listed.map((service) => (
            <div key={service.id} className="flex items-center gap-3">
              <Checkbox
                id={`${id}-service-${service.id}`}
                checked={chosen.includes(service.id)}
                disabled={disabled}
                onCheckedChange={(next) => {
                  if (next === true) {
                    onPick?.(service)
                    setPicked((names) => ({
                      ...names,
                      [service.id]: service.name,
                    }))
                  }
                  const others = chosen.filter((entry) => entry !== service.id)
                  onChange(next === true ? [...others, service.id] : others)
                }}
              />
              <Label
                htmlFor={`${id}-service-${service.id}`}
                className="min-w-0 [overflow-wrap:anywhere]"
              >
                {service.name}
              </Label>
            </div>
          ))}
        </div>
      )}
      {(servicesTotal ?? 0) > services.length && (
        <p className="text-xs text-muted-foreground">
          Showing the first {services.length} of {servicesTotal} services.
          {onServicesSearch && ' Search to find the others.'} At most {max} can
          be chosen.
        </p>
      )}
    </>
  )
}
