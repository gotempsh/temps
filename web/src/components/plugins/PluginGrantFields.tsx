// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { Badge } from '@/components/ui/badge'
import {
  Sparkles,
  Folder,
  Layers,
  Rocket,
  Radio,
  Eye,
  Pencil,
  ShieldCheck,
} from 'lucide-react'
import { type PluginPermissionRequirement } from '@/lib/plugin-grants'
import { useId, useState } from 'react'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  pluginPermissionLabels,
  pluginPermissionValues,
  withPermissionScope,
  type PluginApiPermissionRequest,
  type PluginGrantsValues,
} from '@/lib/plugin-grants'
import { PluginApiAccess } from './PluginApiAccess'
import { PluginPermissionReach } from './PluginPermissionReach'
import type { PluginServiceList } from './PluginServicePicker'
import { PluginWriteScopeFields } from './PluginWriteScope'

export function PluginGrantFields({
  value,
  onChange,
  disabled,
  requested,
  requirements,
  apiRequests = [],
  limitable = [],
  services = [],
  onServicesSearch,
  ...listed
}: {
  value: PluginGrantsValues
  onChange: (value: PluginGrantsValues) => void
  disabled?: boolean
  /** What the plugin's manifest asks for. Only that can be allowed. */
  requested?: PluginGrantsValues['permissions']
  requirements?: PluginPermissionRequirement[] | null
  /** The data its manifest asks to read, with what for. */
  apiRequests?: readonly PluginApiPermissionRequest[]
  /** The entries of `requested` that can be limited to some services. */
  limitable?: PluginGrantsValues['permissions']
} & Partial<PluginServiceList>) {
  const id = useId()
  // The names of the services chosen here, kept while their list is closed.
  const [picked, setPicked] = useState<Record<number, string>>({})
  const list: PluginServiceList = {
    services,
    onServicesSearch,
    ...listed,
    serviceNames: { ...listed.serviceNames, ...picked },
    onPick: (service) =>
      setPicked((names) => ({ ...names, [service.id]: service.name })),
  }
  // One list of services is open at a time, and each opens unfiltered.
  const [choosing, setChoosing] = useState<string | null>(null)
  function choose(permission: string | null) {
    setChoosing(permission)
    onServicesSearch?.('')
  }
  const icons = {
    ai_generate: Sparkles,
    projects_read: Folder,
    environments_read: Layers,
    deployments_read: Rocket,
    events_read: Radio,
    api_read: Eye,
    api_write: Pencil,
  }
  // Like an app's permission screen: what the plugin asks for, plus anything
  // it still holds from before it stopped asking, so that can be taken away.
  const visible = requirements
    ? pluginPermissionValues.filter((p) =>
        requirements.some((r) => r.permission === p)
      )
    : requested
      ? pluginPermissionValues.filter(
          (p) => requested.includes(p) || value.permissions.includes(p)
        )
      : pluginPermissionValues
  const asksNothing = visible.length === 0 && apiRequests.length === 0
  return (
    <div className="space-y-4">
      <p className="text-sm text-muted-foreground">
        {requirements
          ? 'Approve the access you want to grant. Optional permissions enable extra features.'
          : requested
            ? 'This plugin asks for the access listed here. Allow only what you want it to have.'
            : 'Permission requirements are not published. Review the source before choosing access.'}{' '}
        Nothing is granted by default.
      </p>
      {asksNothing && (
        <p className="flex items-center gap-2 text-sm">
          <ShieldCheck className="size-4 text-muted-foreground" />
          No host API permissions requested.
        </p>
      )}
      <div
        className={
          visible.length === 0 ? 'hidden' : 'divide-y rounded-lg border'
        }
      >
        {visible.map((permission) => {
          const requirement = requirements?.find(
            (r) => r.permission === permission
          )
          const Icon = icons[permission]
          const text = pluginPermissionLabels[permission]
          const declared = !requested || requested.includes(permission)
          return (
            <div key={permission} className="flex items-start gap-3 p-3">
              <Checkbox
                id={`${id}-${permission}`}
                checked={value.permissions.includes(permission)}
                disabled={
                  disabled ||
                  (!declared && !value.permissions.includes(permission))
                }
                aria-describedby={`${id}-${permission}-description`}
                onCheckedChange={(checked) =>
                  onChange({
                    ...value,
                    permissions:
                      checked === true
                        ? [
                            ...value.permissions.filter(
                              (p) => p !== permission
                            ),
                            permission,
                          ]
                        : value.permissions.filter((p) => p !== permission),
                  })
                }
              />
              <div className="min-w-0 space-y-1">
                <div className="flex flex-wrap items-center gap-2">
                  <Icon
                    className="size-4 text-muted-foreground"
                    aria-hidden="true"
                  />
                  <Label htmlFor={`${id}-${permission}`}>{text.label}</Label>
                  {requirement && (
                    <Badge variant="secondary">
                      {requirement.required ? 'Required' : 'Optional'}
                    </Badge>
                  )}
                </div>
                <p
                  id={`${id}-${permission}-description`}
                  className="text-sm text-muted-foreground"
                >
                  {requirement?.reason || text.description}
                  {!declared &&
                    ' No longer requested by this plugin; once removed it cannot be allowed again.'}
                </p>
                {value.permissions.includes(permission) &&
                  limitable.includes(permission) && (
                    <PluginPermissionReach
                      label={text.label}
                      reach={
                        value.permission_projects.find(
                          (scope) => scope.permission === permission
                        )?.project_ids ?? null
                      }
                      onChange={(reach) =>
                        onChange({
                          ...value,
                          permission_projects: withPermissionScope(
                            value.permission_projects,
                            permission,
                            // Every service is no limit at all.
                            reach ?? undefined
                          ),
                        })
                      }
                      canTurnOff={false}
                      canLimit
                      disabled={disabled}
                      choosing={choosing === permission}
                      onChoosing={(open) => choose(open ? permission : null)}
                      list={list}
                    />
                  )}
              </div>
            </div>
          )
        })}
      </div>
      <PluginApiAccess
        requests={apiRequests}
        value={value.api_permissions}
        onChange={(api_permissions) => onChange({ ...value, api_permissions })}
        disabled={disabled}
        choosing={choosing}
        onChoosing={choose}
        list={list}
      />
      {value.permissions.includes('api_write') && (
        <PluginWriteScopeFields
          value={value}
          onChange={onChange}
          disabled={disabled}
          {...list}
        />
      )}
      {value.permissions.includes('ai_generate') && (
        <div className="grid gap-4 sm:grid-cols-2">
          <div className="space-y-2">
            <Label htmlFor={`${id}-daily`}>AI calls per day</Label>
            <Input
              id={`${id}-daily`}
              type="number"
              min={0}
              max={10000}
              step={1}
              value={
                Number.isNaN(value.ai_daily_call_limit)
                  ? ''
                  : value.ai_daily_call_limit
              }
              disabled={disabled}
              onChange={(event) =>
                onChange({
                  ...value,
                  ai_daily_call_limit: event.currentTarget.valueAsNumber,
                })
              }
            />
            <p className="text-xs text-muted-foreground">
              Set to 0 to pause AI calls. Failed attempts may count toward this
              limit.
            </p>
          </div>
          <div className="space-y-2">
            <Label htmlFor={`${id}-tokens`}>
              Maximum output tokens per call
            </Label>
            <Input
              id={`${id}-tokens`}
              type="number"
              min={1}
              max={4096}
              step={1}
              value={
                Number.isNaN(value.ai_max_output_tokens)
                  ? ''
                  : value.ai_max_output_tokens
              }
              disabled={disabled}
              onChange={(event) =>
                onChange({
                  ...value,
                  ai_max_output_tokens: event.currentTarget.valueAsNumber,
                })
              }
            />
            <p className="text-xs text-muted-foreground">
              Call and token limits are not a currency budget; provider charges
              vary.
            </p>
          </div>
        </div>
      )}
    </div>
  )
}
