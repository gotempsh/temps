// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { SegmentedControl } from '@/components/ui/segmented-control'
import { Button } from '@/components/ui/button'
import { MAX_READ_SERVICES } from '@/lib/plugin-grants'
import {
  PluginServicePicker,
  type PluginServiceList,
} from './PluginServicePicker'

/** The services a permission reaches; `undefined` while it is off. */
type Reach = number[] | null | undefined

type ReachMode = 'off' | 'all' | 'some'

const reachMode = (reach: Reach): ReachMode =>
  reach === undefined ? 'off' : reach === null ? 'all' : 'some'

/**
 * How far one permission reaches: nowhere, every service, or the services
 * chosen here. The list of services is shown for one permission at a time,
 * so many of them stay readable.
 */
export function PluginPermissionReach({
  label,
  reach,
  onChange,
  canTurnOff,
  canLimit,
  disabled,
  choosing,
  onChoosing,
  list,
}: {
  /** The permission, for assistive technology. */
  label: string
  reach: Reach
  onChange: (reach: Reach) => void
  /** Without it the permission is switched somewhere else. */
  canTurnOff: boolean
  /** Without it the permission covers the whole installation. */
  canLimit: boolean
  disabled?: boolean
  /** Whether its list of services is the one that is open. */
  choosing: boolean
  onChoosing: (open: boolean) => void
  list: PluginServiceList
}) {
  const chosen = reach ?? []
  const options: { value: ReachMode; label: string }[] = [
    ...(canTurnOff ? [{ value: 'off' as const, label: 'Off' }] : []),
    ...(canLimit
      ? [
          { value: 'all' as const, label: 'All services' },
          { value: 'some' as const, label: 'Chosen services' },
        ]
      : [{ value: 'all' as const, label: 'Allowed' }]),
  ]
  return (
    <fieldset className="min-w-0 space-y-2" disabled={disabled}>
      <SegmentedControl
        label={`Access: ${label}`}
        options={options}
        value={reachMode(reach)}
        onValueChange={(next) => {
          if (disabled) return
          onChoosing(next === 'some')
          if (next === reachMode(reach)) return
          onChange(next === 'off' ? undefined : next === 'all' ? null : [])
        }}
      />
      {reachMode(reach) === 'some' && (
        <div className="space-y-2">
          <div className="flex flex-wrap items-center gap-2 text-sm text-muted-foreground">
            <span>
              {chosen.length === 0
                ? 'No service chosen yet.'
                : chosen.length === 1
                  ? '1 service chosen.'
                  : `${chosen.length} services chosen.`}
            </span>
            <Button
              type="button"
              variant="outline"
              size="sm"
              aria-expanded={choosing}
              title={`Choose services: ${label}`}
              onClick={() => onChoosing(!choosing)}
            >
              {choosing ? 'Done' : 'Choose services'}
            </Button>
          </div>
          {choosing && (
            <PluginServicePicker
              chosen={chosen}
              onChange={onChange}
              max={MAX_READ_SERVICES}
              disabled={disabled}
              {...list}
            />
          )}
        </div>
      )}
    </fieldset>
  )
}
